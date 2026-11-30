#![cfg(windows)]

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

const EXE: &str = "TackleCast.exe";
const BUILD_INFO: &str = "build-info.json";

#[test]
fn startup_restores_a_replaced_windows_executable_and_relaunches() {
    let install = tempfile::tempdir().unwrap();
    let root = install.path();
    let work = root.join(".update-staging/update-TestRecovery");
    let payload = work.join("payload");
    let backup = work.join("backup");
    let launch_dir = root.join("launch");
    fs::create_dir_all(&payload).unwrap();
    fs::create_dir(&backup).unwrap();
    fs::create_dir(&launch_dir).unwrap();

    let current_exe = env!("CARGO_BIN_EXE_tacklecast");
    fs::copy(current_exe, root.join(EXE)).unwrap();
    fs::copy(current_exe, payload.join(EXE)).unwrap();
    fs::copy(current_exe, backup.join(EXE)).unwrap();
    // Appended bytes distinguish the old executable without changing its behavior.
    OpenOptions::new()
        .append(true)
        .open(backup.join(EXE))
        .unwrap()
        .write_all(b"previous executable")
        .unwrap();
    let old_metadata = br#"{"version":"2.99.0"}"#;
    fs::write(backup.join(BUILD_INFO), old_metadata).unwrap();
    fs::write(root.join(BUILD_INFO), br#"{"version":"3.0.0"}"#).unwrap();
    fs::write(root.join("new.txt"), "added by the interrupted update").unwrap();
    fs::write(
        work.join("transaction.json"),
        br#"[{"path":"build-info.json","existed":true},
             {"path":"new.txt","existed":false},
             {"path":"TackleCast.exe","existed":true}]"#,
    )
    .unwrap();

    let status = Command::new(root.join(EXE))
        .args(["--no-updates", "--list-capture-modes=update-test-no-device"])
        .current_dir(&launch_dir)
        .env("RUST_LOG", "info")
        .status()
        .unwrap();
    assert!(status.success(), "recovery handoff exited with {status}");

    let deadline = Instant::now() + Duration::from_secs(25);
    while !relaunch_finished(root, &launch_dir) {
        assert!(
            Instant::now() < deadline,
            "restored application did not relaunch and exit: {:?}",
            fs::read_to_string(work.join("update-error.log"))
        );
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(fs::read(root.join(BUILD_INFO)).unwrap(), old_metadata);
    assert!(!root.join("new.txt").exists());
    let executable = fs::read(root.join(EXE)).unwrap();
    assert!(executable.ends_with(b"previous executable"));
}

fn relaunch_finished(root: &Path, launch_dir: &Path) -> bool {
    // Debug builds log relative to the launch directory. The startup message
    // is emitted after recovery, when the restored executable runs normally.
    let Ok(logs) = fs::read_dir(launch_dir.join("logs")) else {
        return false;
    };
    let started = logs
        .filter_map(Result::ok)
        .filter_map(|entry| fs::read_to_string(entry.path()).ok())
        .any(|log| log.contains("====== TackleCast starting ======"));
    // The capture-mode query exits after startup. A free lock confirms the
    // restored process honored the original arguments and did not open the UI.
    started
        && OpenOptions::new()
            .read(true)
            .write(true)
            .open(root.join(".update.lock"))
            .is_ok_and(|lock| lock.try_lock().is_ok())
}
