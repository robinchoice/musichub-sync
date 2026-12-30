#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{mpsc, Mutex};

use musichub_sync_core::cli;
use serde_json::{json, Value};

#[path = "../../app/src-tauri/src/state.rs"]
#[allow(dead_code)]
mod state;
use state::{Config, ProjectInfo, Status};

// A forked client can briefly hold the listener open between drop and rebind.
static CLIENT: Mutex<()> = Mutex::new(());

fn run(home: &Path, args: &[&str]) -> Output {
    let _guard = CLIENT.lock().unwrap();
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
    for args in [
        &["link", "p", "t", "/folder"][..],
        &["approve", "p", "t", "/folder", "--confirm", "id"],
        &["preview", "p", "t", "relative"],
    ] {
        assert_eq!(run(home.path(), args).status.code(), Some(2));
    }
    let result = run(home.path(), &["status"]);
    assert_eq!(result.status.code(), Some(1));
    assert!(result.stdout.is_empty());
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test]
fn private_socket_recovers_after_restart_and_refuses_a_shared_directory() {
    let _guard = CLIENT.lock().unwrap();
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

#[test]
fn regression_ten_song_links_keep_pending_files_local_even_after_the_first_approval() {
    use musichub_sync_core::{hub::HttpHub, run::Syncer, scan::sha256};
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    let home = tempfile::tempdir().unwrap();
    let root = home.path().canonicalize().unwrap();
    let file = root.join("config.json");
    let data = root.join("data");
    let listener = cli::listen(&root.join(".musichub-sync")).unwrap();
    let (kick, kicks) = mpsc::channel();
    let mut config = Config::default();
    config.account = Some("test@example.org".into());
    config.email = config.account.clone();
    config.folder = Some(root.join("Mirror"));
    config.ready = true;
    config.excluded.push("excluded".into());
    let config = Mutex::new(config);
    let status = Mutex::new(Status { state: "synced".into(), ..Status::default() });
    let now = || std::time::UNIX_EPOCH.elapsed().unwrap().as_secs() + 60;

    let other = root.join("Other");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("Other.wav"), b"audio").unwrap();
    let hash = sha256(&other.join("Other.wav")).unwrap();
    let tracks = (0..10).map(|i| json!({
        "id":format!("t{i}"), "name":"Song", "versions":[],
        "stems":[{"id":format!("s{i}"), "name":"Bass", "originalFileName":"Bass.wav", "fileSize":5, "sha256":hash}]
    })).collect::<Vec<_>>();
    let remote = Mutex::new(json!({"projects":[{"id":"p","name":"Band","canUpload":true,"tracks":tracks}]}));
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", http.local_addr().unwrap());
    let hub = || HttpHub::new(&base, "synthetic");
    let mut syncer = Syncer::new(hub(), Path::new(""), &data, "test@example.org");
    let mut round = || {
        let config = config.lock().unwrap();
        let songs = config.songs.as_deref().unwrap();
        let report = syncer.songs(songs, config.folder.as_deref(), now(), || false, |_| {}).unwrap();
        assert!(report.uploaded.is_empty() && report.downloaded.is_empty(), "{report:?}");
        assert_eq!(report.reviewed_tracks.len(), songs.len(), "{report:?}");
        status.lock().unwrap().finish_round(report, vec![], now());
    };
    let call = |args: &[&str], success: bool, wake| {
        let output = std::thread::scope(|scope| {
            let client = scope.spawn(|| run(&root, args));
            let (stream, _) = listener.accept().unwrap();
            cli::serve(stream, |cmd| state::control(cmd, &config, &status, &file, &data, &kick, |_| Ok(hub()), now)).unwrap();
            client.join().unwrap()
        });
        assert_eq!(output.status.success(), success, "{args:?} {output:?}");
        assert_eq!(kicks.try_recv().is_ok(), wake, "{args:?}");
        if !success {
            assert!(output.stdout.is_empty() && !output.stderr.is_empty());
            return Value::Null;
        }
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(!text.contains("test@example.org") && !text.contains("synthetic"));
        serde_json::from_str::<Value>(&text).unwrap()
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for stream in http.incoming() {
                let mut stream = BufReader::new(stream.unwrap());
                let mut lines = (&mut stream).lines().map(Result::unwrap);
                let Some(line) = lines.next() else { break };
                assert_eq!(line, "GET /api/v1/sync/state HTTP/1.1");
                assert!(lines.any(|l| l.is_empty()));
                let body = remote.lock().unwrap().to_string();
                write!(stream.get_mut(), "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        struct Stop(std::net::SocketAddr);
        impl Drop for Stop {
            fn drop(&mut self) { let _ = std::net::TcpStream::connect(self.0); }
        }
        let _stop = Stop(http.local_addr().unwrap());
        let list = call(&["songs"], true, false);
        assert_eq!(list["projects"][0]["tracks"][9]["id"], "t9");
        assert_eq!(list["songs"], json!([]));
        for i in 0..10 {
            let track = format!("t{i}");
            let folder = root.join(format!("Song {i}"));
            let path = folder.to_str().unwrap();
            fs::create_dir_all(folder.join("Stems")).unwrap();
            let bass = folder.join("Stems/Bass.wav");
            let extra = folder.join("Stems/Extra.wav");
            fs::write(&bass, b"audio").unwrap();
            fs::write(&extra, b"extra").unwrap();
            let preview = || call(&["preview", "p", &track, path], true, false)["preview"].clone();
            let plan = preview();
            assert_eq!(plan["stopsMirror"], i == 0);
            assert_eq!(plan["matches"][0]["remoteId"], format!("s{i}"));
            assert_eq!(plan["pending"][0]["path"], "Stems/Extra.wav");
            assert_eq!(plan["downloadBytes"], 0);
            assert!(!folder.join("Versionen").exists());
            let id = plan["previewId"].as_str().unwrap();
            let link = ["link", "p", &track, path, "--confirm", id];
            if i == 0 {
                call(&["preview", "wrong", &track, path], false, false);
                call(&["preview", "p", "missing", path], false, false);
                call(&["link", "p", "t1", path, "--confirm", id], false, false);
                fs::write(&bass, b"other").unwrap();
                let conflict = preview();
                assert_eq!(conflict["downloadBytes"], 5);
                assert!(conflict["downloads"][0]["keepLocalAs"].is_string());
                call(&link, false, false);
                assert_eq!(fs::read(&bass).unwrap(), b"other");
                fs::write(&bass, b"audio").unwrap();
                remote.lock().unwrap()["projects"][0]["canUpload"] = json!(false);
                call(&link, false, false);
                remote.lock().unwrap()["projects"][0]["canUpload"] = json!(true);
                assert!(!file.exists() && !data.exists() && !folder.join("Versionen").exists());
            }
            assert_eq!(call(&link, true, true)["approved"], false);
            if i == 0 {
                call(&link, false, false);
                call(&["preview", "p", "t1", path], false, false);
                call(&["preview", "p", "t1", folder.join("Stems").to_str().unwrap()], false, false);
                let before = preview();
                call(&["approve", "p", &track, path, "--keep-local", before["previewId"].as_str().unwrap()], false, false);
            }
            round();
            let review = preview();
            assert_eq!(review["linked"], true);
            let approve = ["approve", "p", &track, path, "--keep-local", review["previewId"].as_str().unwrap()];
            if i == 0 {
                fs::write(&extra, b"drift").unwrap();
                call(&approve, false, false);
                let changed = preview();
                call(&["approve", "p", &track, path, "--keep-local", changed["previewId"].as_str().unwrap()], false, false);
                fs::write(&extra, b"extra").unwrap();
            }
            assert_eq!(call(&approve, true, true)["approved"], true);
            round();
            if i == 0 {
                fs::write(folder.join("Raw.wav"), b"new").unwrap();
                round();
                let later = preview();
                assert_eq!(later["pending"][0]["path"], "Raw.wav");
                call(&["approve", "p", &track, path, "--keep-local", later["previewId"].as_str().unwrap()], true, true);
                round();
                assert_eq!(preview()["pending"], json!([]));
            }
        }
        let list = call(&["songs"], true, false);
        let songs = list["songs"].as_array().unwrap();
        assert_eq!(songs.len(), 10);
        assert!(songs.iter().all(|s| s["approved"] == true && s["reviewed"] == true && s["pending"] == json!([])));
    });
    let saved: Config = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(saved.excluded, ["excluded"]);
    for (i, song) in saved.songs.unwrap().iter().enumerate() {
        assert_eq!(song.track_id, format!("t{i}"));
        assert_eq!(song.folder, root.join(format!("Song {i}")));
        assert_eq!(song.choices.len(), if i == 0 { 2 } else { 1 });
        assert!(song.since.is_some() && song.choices.iter().all(|c| c.kind.is_none()));
        assert_eq!(fs::read(song.folder.join("Stems/Extra.wav")).unwrap(), b"extra");
    }
    assert_eq!(fs::read_dir(&other).unwrap().count(), 1);
    assert!(!root.join("Mirror").exists());
}

#[test]
fn regression_slow_song_preview_does_not_hold_up_pause() {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    let pair = |command: cli::Command| {
        let (mut client, server) = UnixStream::pair().unwrap();
        client.write_all(&serde_json::to_vec(&command).unwrap()).unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        (client, Ok(server))
    };
    let (_preview, first) = pair(cli::Command::Songs(cli::SongCommand::Folder {
        project_id: "p".into(), track_id: "t".into(), folder: "/song".into(), action: cli::SongAction::Preview,
    }));
    let (_pause, second) = pair(cli::Command::Pause);
    let (tx, rx) = mpsc::channel();
    let rx = Mutex::new(rx);
    cli::serve_connections([first, second].into_iter(), |cmd| {
        match cmd {
            cli::Command::Pause => tx.send(()).unwrap(),
            _ => rx.lock().unwrap().recv_timeout(Duration::from_secs(2)).unwrap(),
        }
        Ok(json!(true))
    }).unwrap();
}
