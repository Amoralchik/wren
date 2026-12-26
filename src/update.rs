//! `wren update`: the newest version from the checkout she was built from,
//! installed as `docs/DEPLOY.md` does it by hand.
//!
//! It needs root, which her own user does not have. The owner runs it in a
//! terminal, or sends `/update` in the chat. She then only leaves an empty
//! file, and systemd starts the update outside of her, if the owner set that
//! up. A version that does not stay up is taken back.

use std::fs::{File, TryLockError};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

/// Where the deploy guide puts everything.
pub const PROGRAM: &str = "/usr/local/bin/wren";
const PREVIOUS: &str = "/usr/local/bin/wren.previous";
pub const DATA_FOLDER: &str = "/var/lib/wren";
pub const DATA_DIR: &str = "WREN_DATA_DIR=/var/lib/wren";
/// `docs/wren-update.path` waits for this file in her data folder.
const REQUEST: &str = "update-requested";
const WAITS_FOR_REQUEST: &str = "wren-update.path";
/// Option for the update that systemd starts.
pub const FROM_CHAT: &str = "--from-chat";
/// The checkout this program was built from.
const SOURCE: &str = env!("CARGO_MANIFEST_DIR");
/// Longer than systemd waits before it starts a crashed service again.
const SETTLE: Duration = Duration::from_secs(8);

/// Runs commands, or pretends to in the tests.
trait Host {
    /// Runs one while the owner watches, and can type a password.
    fn show(&self, command: &[&str]) -> Result<(), String>;
    /// Runs one for its output.
    fn read(&self, command: &[&str]) -> Result<String, String>;
    fn wait(&self);
}

struct Server;

impl Host for Server {
    fn show(&self, command: &[&str]) -> Result<(), String> {
        println!("> {}", command.join(" "));
        let status = Command::new(command[0])
            .args(&command[1..])
            .status()
            .map_err(|error| format!("could not start '{}': {error}", command[0]))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("'{}' failed", command.join(" ")))
        }
    }

    fn read(&self, command: &[&str]) -> Result<String, String> {
        run_command(command)
    }

    fn wait(&self) {
        thread::sleep(SETTLE);
    }
}

/// Runs a command for its output.
pub fn run_command(command: &[&str]) -> Result<String, String> {
    let output = Command::new(command[0])
        .args(&command[1..])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("could not start '{}': {error}", command[0]))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        let error = String::from_utf8_lossy(&output.stderr);
        Err(format!("'{}' failed: {}", command.join(" "), error.trim()))
    }
}

/// Asks systemd for an update. Returns the answer for the owner.
pub fn request(data_dir: &Path) -> String {
    let waits = Server.read(&["systemctl", "is-active", WAITS_FOR_REQUEST]);
    if waits.is_err() {
        return "Updating from the chat is not set up on the server. Section 10 of docs/DEPLOY.md \
                shows how, and it has to be done only once."
            .to_owned();
    }
    if !is_watched(data_dir) {
        return format!(
            "Updating from the chat works only when my data is in {DATA_FOLDER}, and it is in {}. \
             Update by hand, as at the end of section 11 of docs/DEPLOY.md.",
            data_dir.display()
        );
    }
    match std::fs::write(data_dir.join(REQUEST), "") {
        Ok(()) => "Looking for a new version. Building one takes a few minutes, and I restart at \
                   the end. I tell you how it went."
            .to_owned(),
        Err(error) => format!("I could not ask for the update: {error}"),
    }
}

/// Whether systemd would see a request in this data folder. In any other one
/// the file would only lie there.
pub fn is_watched(data_dir: &Path) -> bool {
    let watched = Path::new(DATA_FOLDER);
    let same = |a: &Path, b: &Path| Some(a.canonicalize().ok()? == b.canonicalize().ok()?);
    data_dir == watched || same(data_dir, watched) == Some(true)
}

/// The update that `request` asked for. The owner gets the result in the
/// chat, from whichever version runs by then.
pub fn run_from_chat() -> Result<String, String> {
    // First, or systemd would start this again and again.
    std::fs::remove_file(Path::new(DATA_FOLDER).join(REQUEST))
        .map_err(|error| format!("could not take the request: {error}"))?;
    let result = run();
    let news = match &result {
        Ok(news) => news.clone(),
        Err(error) => format!("The update did not work: {error}."),
    };
    // As her user: root should not write in a folder that is hers.
    Server.show(&["sudo", "-u", "wren", DATA_DIR, PROGRAM, "tell", &news])?;
    result
}

/// Updates her. Returns what to tell the owner.
pub fn run() -> Result<String, String> {
    if !cfg!(target_os = "linux") {
        return Err("update works on the server only, as set up in docs/DEPLOY.md".to_owned());
    }
    if !Path::new(SOURCE).join(".git").exists() {
        return Err(format!(
            "the checkout she was built from is not in '{SOURCE}' any more; install by hand as in \
             docs/DEPLOY.md"
        ));
    }
    // Two at once would take each other's restarts for crashes, and could
    // leave a broken version installed.
    let checkout =
        File::open(SOURCE).map_err(|error| format!("could not open '{SOURCE}': {error}"))?;
    match checkout.try_lock() {
        Ok(()) => update(&Server, SOURCE),
        Err(TryLockError::WouldBlock) => Err("another update is running already".to_owned()),
        Err(TryLockError::Error(error)) => Err(format!("could not lock '{SOURCE}': {error}")),
    }
}

fn update(host: &dyn Host, source: &str) -> Result<String, String> {
    // Root must not leave files in the checkout that its owner cannot change,
    // or build as root what someone else can edit.
    let owner = if host.read(&["id", "-u"])? == "0" {
        Some(host.read(&["stat", "-c", "%U", source])?)
    } else {
        None
    };
    let as_owner = |login: &'static str, command: &[&'static str], rest: &[&str]| {
        let mut words = Vec::new();
        if let Some(owner) = &owner {
            words.extend(["sudo", "-u", owner, login]);
        }
        words.extend(command);
        words.extend(rest);
        words.into_iter().map(str::to_owned).collect::<Vec<_>>()
    };
    let git = |rest: &[&str]| as_owner("-H", &["git", "-C"], &[&[source], rest].concat());

    let branch = host.read(&words(&git(&["branch", "--show-current"])))?;
    if branch != "main" {
        return Err(format!("'{source}' is not on the branch main"));
    }
    let edited = git(&["status", "--porcelain", "-uno"]);
    if !host.read(&words(&edited))?.is_empty() {
        return Err(format!("'{source}' has changes that are not committed"));
    }

    host.show(&words(&git(&["fetch", "origin", "main"])))?;
    let log = [
        "log",
        "--format=- %s",
        "--no-merges",
        "-20",
        "HEAD..FETCH_HEAD",
    ];
    let mut news = host.read(&words(&git(&log)))?;
    if !news.is_empty() {
        news = format!("\nNew:\n{news}");
    }
    host.show(&words(&git(&["merge", "--ff-only", "FETCH_HEAD"])))?;
    // Even without news: an earlier update may have stopped here.
    let manifest = format!("{source}/Cargo.toml");
    let target = format!("{source}/target");
    // With a login shell: rustup puts cargo in a folder of the user's own.
    let compile = as_owner(
        "-i",
        &["cargo", "build", "--release", "--locked"],
        &["--manifest-path", &manifest, "--target-dir", &target],
    );
    host.show(&words(&compile))?;
    let built = format!("{target}/release/wren");
    if host.read(&["cmp", &built, PROGRAM]).is_ok() {
        return Ok("Already up to date.".to_owned());
    }

    let ran_before = steady(host);
    host.show(&["sudo", "-u", "wren", DATA_DIR, PROGRAM, "backup"])?;
    host.show(&["sudo", "install", PROGRAM, PREVIOUS])?;
    let started = host
        .show(&["sudo", "install", &built, PROGRAM])
        .and_then(|()| restart(host));
    match started {
        Ok(()) => Ok(format!("Updated and running.{news}")),
        // Nothing to go back to: she did not run with the old version either.
        Err(error) if !ran_before => Err(format!(
            "{error}. The old version was not running either, so the new one stays. \
             'journalctl -u wren' says more"
        )),
        Err(error) => {
            host.show(&["sudo", "install", PREVIOUS, PROGRAM])
                .and_then(|()| restart(host))
                .map_err(|again| {
                    format!(
                        "{error}, and going back failed too: {again}. The old version is \
                         '{PREVIOUS}'"
                    )
                })?;
            Err(format!(
                "{error}. The old version is back and running. 'journalctl -u wren' says more"
            ))
        }
    }
}

fn words(command: &[String]) -> Vec<&str> {
    command.iter().map(String::as_str).collect()
}

fn restart(host: &dyn Host) -> Result<(), String> {
    host.show(&["sudo", "systemctl", "restart", "wren"])?;
    if steady(host) {
        Ok(())
    } else {
        Err("the new version did not stay up".to_owned())
    }
}

/// Whether the same process is running for a while. Right after a start even
/// one that is about to crash counts as active.
fn steady(host: &dyn Host) -> bool {
    let process = || {
        host.read(&["systemctl", "is-active", "wren"])?;
        host.read(&["systemctl", "show", "wren", "-p", "MainPID"])
    };
    let Ok(before) = process() else {
        return false;
    };
    host.wait();
    process() == Ok(before)
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use std::path::Path;

    use super::{DATA_DIR, DATA_FOLDER, Host, is_watched, update};

    #[allow(clippy::struct_excessive_bools)]
    #[derive(Default)]
    struct Fake {
        shown: RefCell<Vec<String>>,
        /// A command that contains this fails.
        fails: &'static str,
        root: bool,
        edited: bool,
        same: bool,
        /// Whether the service crashes all the time with the old version, and
        /// with the new one.
        old_crashes: bool,
        new_crashes: bool,
        new_installed: Cell<bool>,
        starts: Cell<u32>,
    }

    impl Host for Fake {
        fn show(&self, command: &[&str]) -> Result<(), String> {
            let line = command.join(" ");
            self.shown.borrow_mut().push(line.clone());
            if !self.fails.is_empty() && line.contains(self.fails) {
                return Err(format!("'{line}' failed"));
            }
            if line.ends_with("/usr/local/bin/wren") {
                self.new_installed.set(line.contains("release/wren"));
            }
            Ok(())
        }

        fn read(&self, command: &[&str]) -> Result<String, String> {
            let answer = match command[0] {
                "id" if self.root => "0".to_owned(),
                "id" => "1000".to_owned(),
                "stat" => "ubuntu".to_owned(),
                "cmp" if self.same => String::new(),
                "cmp" => return Err("they differ".to_owned()),
                "systemctl" => self.starts.get().to_string(),
                _ if command.contains(&"branch") => "main".to_owned(),
                _ if command.contains(&"status") && self.edited => " M a".to_owned(),
                _ => String::new(),
            };
            Ok(answer)
        }

        fn wait(&self) {
            let crashes = if self.new_installed.get() {
                self.new_crashes
            } else {
                self.old_crashes
            };
            if crashes {
                self.starts.set(self.starts.get() + 1);
            }
        }
    }

    impl Fake {
        fn installs(&self) -> usize {
            let shown = self.shown.borrow();
            shown.iter().filter(|c| c.contains("sudo")).count()
        }
    }

    #[test]
    fn only_the_folder_of_the_guide_is_watched_for_requests() {
        assert!(DATA_DIR.ends_with(&format!("={DATA_FOLDER}")));
        assert!(is_watched(Path::new("/var/lib/wren/")));
        assert!(!is_watched(&std::env::temp_dir()));
        assert!(!is_watched(Path::new("data")));
    }

    #[test]
    fn a_new_version_is_backed_up_installed_and_started_in_this_order() {
        let host = Fake::default();
        assert!(update(&host, "/src").expect("updates").contains("Updated"));
        let shown = host.shown.borrow();
        assert_eq!(
            shown[3..],
            [
                "sudo -u wren WREN_DATA_DIR=/var/lib/wren /usr/local/bin/wren backup",
                "sudo install /usr/local/bin/wren /usr/local/bin/wren.previous",
                "sudo install /src/target/release/wren /usr/local/bin/wren",
                "sudo systemctl restart wren",
            ]
        );
    }

    #[test]
    fn a_version_that_crashes_is_taken_back() {
        let host = Fake {
            new_crashes: true,
            ..Fake::default()
        };
        let error = update(&host, "/src").expect_err("crashes");
        assert!(error.contains("The old version is back"), "{error}");
        assert!(!host.new_installed.get());

        // There is nothing to go back to when the old one crashed as well.
        let host = Fake {
            old_crashes: true,
            new_crashes: true,
            ..Fake::default()
        };
        let error = update(&host, "/src").expect_err("crashes");
        assert!(error.contains("not running either"), "{error}");
        assert!(host.new_installed.get());
    }

    #[test]
    fn nothing_is_installed_without_need_or_after_a_failure() {
        let host = Fake {
            same: true,
            ..Fake::default()
        };
        assert!(update(&host, "/src").expect("fine").contains("up to date"));
        assert_eq!(host.installs(), 0);

        for fails in ["fetch", "merge", "cargo"] {
            let host = Fake {
                fails,
                ..Fake::default()
            };
            assert!(update(&host, "/src").is_err());
            assert_eq!(host.installs(), 0, "{fails}");
        }
        let host = Fake {
            fails: "backup",
            ..Fake::default()
        };
        assert!(update(&host, "/src").is_err());
        assert_eq!(host.installs(), 1, "went on without a backup");
    }

    #[test]
    fn root_builds_as_the_owner_of_the_checkout() {
        let host = Fake {
            root: true,
            ..Fake::default()
        };
        update(&host, "/src").expect("updates");
        let shown = host.shown.borrow();
        assert_eq!(shown.len(), 7);
        assert!(shown[0].starts_with("sudo -u ubuntu -H git -C /src fetch"));
        assert!(shown[1].starts_with("sudo -u ubuntu -H git -C /src merge"));
        assert!(shown[2].starts_with("sudo -u ubuntu -i cargo build"));
    }

    #[test]
    fn it_leaves_a_checkout_with_changes_alone() {
        let host = Fake {
            edited: true,
            ..Fake::default()
        };
        assert!(update(&host, "/src").is_err());
        assert!(host.shown.borrow().is_empty());
    }
}
