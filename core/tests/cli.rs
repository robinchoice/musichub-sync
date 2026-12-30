#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::mpsc;

use musichub_sync_core::cli;
use serde_json::{json, Value};

#[path = "../../app/src-tauri/src/state.rs"]
#[allow(dead_code)]
mod state;
use state::{Config, ProjectInfo, Status};

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_musichub-sync-cli"))
        .env("HOME", home)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn regression_cli_never_launches_the_tray_when_the_app_is_absent() {
    let home = tempfile::tempdir().unwrap();
    assert!(run(home.path(), &["--help"]).status.success());
    assert_eq!(run(home.path(), &["pause", "extra"]).status.code(), Some(2));
    let result = run(home.path(), &["status"]);
    assert_eq!(result.status.code(), Some(1));
    assert!(result.stdout.is_empty());
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn private_socket_recovers_after_restart_and_refuses_a_shared_directory() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".musichub-sync");
    drop(cli::listen(&dir).unwrap());
    drop(cli::listen(&dir).unwrap());
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(cli::listen(&dir).is_err());
}

#[test]
fn cli_queries_and_configures_the_running_sync_loop_without_a_display() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("config.json");
    let listener = cli::listen(&home.path().join(".musichub-sync")).unwrap();
    let (kick, kicks) = mpsc::channel();
    let mut config = Config::default();
    config.email = Some("private@example.org".into());
    config.ready = true;
    let mut status = Status { state: "synced".into(), last_sync: Some(1), ..Status::default() };
    status.projects.push(ProjectInfo { id: "p".into(), name: "private".into(), ..ProjectInfo::default() });
    let mut call = |args: &[&str], success, wake| {
        let output = std::thread::scope(|scope| {
            let client = scope.spawn(|| run(home.path(), args));
            let (stream, _) = listener.accept().unwrap();
            cli::serve(stream, |cmd| config.control(cmd, &status, &file, &kick)).unwrap();
            client.join().unwrap()
        });
        assert_eq!(output.status.success(), success, "{args:?} {output:?}");
        assert_eq!(kicks.try_recv().is_ok(), wake);
        if success {
            assert!(!String::from_utf8_lossy(&output.stdout).contains("private"));
            serde_json::from_slice::<Value>(&output.stdout).unwrap()
        } else {
            assert!(!output.stderr.is_empty());
            Value::Null
        }
    };
    assert_eq!(call(&["status"], true, false)["projects"], json!(["p"]));
    call(&["exclude", "unknown"], false, false);
    assert!(!file.exists());
    call(&["pause"], true, true);
    call(&["sync"], false, false);
    call(&["exclude", "p"], true, true);
    let saved: Config = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert!(saved.paused && saved.excluded == ["p"]);
    assert_eq!(call(&["status"], true, false)["paused"], true);
    assert_eq!(call(&["include", "p"], true, true)["excluded"], json!([]));
    call(&["resume"], true, true);
    assert_eq!(call(&["sync"], true, true)["queued"], true);
}

#[test]
fn regression_can_exclude_before_first_sync_after_paused_restart() {
    let home = tempfile::tempdir().unwrap();
    let (kick, _) = mpsc::channel();
    let mut config = Config::default();
    config.paused = true;
    let status = Status { state: "paused".into(), ..Status::default() };
    let exclude = cli::Command::Project { id: "p".into(), sync: false };
    config.control(exclude, &status, &home.path().join("config.json"), &kick).unwrap();
    assert!(config.paused && config.excluded == ["p"]);
}

#[test]
fn rejected_changes_leave_memory_and_sync_untouched() {
    let home = tempfile::tempdir().unwrap();
    let (kick, kicks) = mpsc::channel();
    let mut config = Config::default();
    let mut status = Status { state: "login".into(), ..Status::default() };
    assert!(config.control(cli::Command::Sync, &status, home.path(), &kick).is_err());
    status.state = "synced".into();
    assert!(config.control(cli::Command::Pause, &status, home.path(), &kick).is_err());
    assert!(!config.paused);
    assert!(kicks.try_recv().is_err());
}
