// Tray app: the sync runs in a background thread, the popover reads its status and starts actions.
// The session token stays in the system keychain and on the Rust side; the popover never sees it.

use std::cell::Cell;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use musichub_sync_core::hub::{Error, HttpHub, Hub};
use musichub_sync_core::layout::file_of;
use musichub_sync_core::login;
use musichub_sync_core::{cli, song::Song, snapshot};
use musichub_sync_core::run::Syncer;

mod state;
use state::{Config, ProjectInfo, Status, UpdateInfo};
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;
use tauri_plugin_positioner::{Position, WindowExt};
use tauri_plugin_updater::{Update, UpdaterExt};

const ROUND: Duration = Duration::from_secs(20);
const KEYRING_SERVICE: &str = "org.pleasance.musichubsync";
const UPDATE_CHECK: Duration = Duration::from_secs(6 * 60 * 60);
// A few updates a second are enough for the progress bar
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

struct Shared {
    config: Mutex<Config>,
    status: Mutex<Status>,
    kick: Sender<()>,
    // A newer release, waiting for the user to install it
    update: Mutex<Option<Update>>,
    sharing: Mutex<()>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn config_file(app: &AppHandle) -> PathBuf {
    app.path().app_config_dir().unwrap_or_default().join("config.json")
}

fn index_dir(app: &AppHandle) -> PathBuf {
    app.path().app_data_dir().unwrap_or_default()
}

fn load_config(app: &AppHandle) -> Config {
    std::fs::read(config_file(app)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

// One entry per server, so a session never goes to a hub it didn't come from
fn keyring(server: &str) -> Result<keyring::Entry, keyring::Error> {
    keyring::Entry::new(KEYRING_SERVICE, server)
}

fn token(config: &Config) -> Option<String> {
    config.verified_token(&keyring(&config.server()).ok()?.get_password().ok()?)
}

fn default_folder(app: &AppHandle) -> PathBuf {
    app.path().home_dir().unwrap_or_default().join("Music Hub")
}

fn set_status(app: &AppHandle, f: impl FnOnce(&mut Status)) {
    let shared = app.state::<Shared>();
    let status = {
        let mut status = shared.status.lock().unwrap();
        f(&mut status);
        status.clone()
    };
    publish(app, status);
}

// Never call with a lock held: the tray waits for the main thread, where the sync commands lock too
fn publish(app: &AppHandle, status: Status) {
    update_tray(app, &status);
    let _ = app.emit("status", status);
}

fn round_status(app: &AppHandle, generation: u64, f: impl FnOnce(&mut Status)) {
    set_status(app, |st| st.from_round(generation, f));
}

fn update_tray(app: &AppHandle, status: &Status) {
    if let Some(tray) = app.tray_by_id("main") {
        let tooltip = match status.state.as_str() {
            "synced" => "Music Hub: alles synchron".to_string(),
            "attention" => format!("Music Hub: braucht dich ({})", status.problems.len()),
            "syncing" => match &status.transfer {
                Some(t) => {
                    let what = if t.upload { "lädt hoch" } else { "lädt herunter" };
                    let percent = t.percent.map(|p| format!(" {p} %")).unwrap_or_default();
                    let count = if t.files > 1 { format!(" ({} von {})", t.file, t.files) } else { String::new() };
                    format!("Music Hub: {what}{percent}{count}")
                }
                None => "Music Hub: gleicht ab …".to_string(),
            },
            "paused" => "Music Hub: pausiert".to_string(),
            "login" | "setup" => "Music Hub: einrichten".to_string(),
            _ => format!("Music Hub: {}", status.message.clone().unwrap_or_default()),
        };
        let _ = tray.set_tooltip(Some(tooltip));
    }
}

// The sync thread: a round every ROUND, or right away when kicked
fn sync_loop(app: AppHandle, kicks: Receiver<()>) {
    // Server, folder and token the syncer was built for; any of them changing means a fresh one
    let mut syncer: Option<(String, PathBuf, String, Syncer<HttpHub>)> = None;
    loop {
        let shared = app.state::<Shared>();
        // This thread owns both the round and installation. The round has saved its index before we get here.
        if shared.status.lock().unwrap().installing() {
            let update = shared.update.lock().unwrap().clone().unwrap();
            match tauri::async_runtime::block_on(update.download_and_install(|_, _| {}, || {})) {
                Ok(()) => app.restart(),
                Err(e) => set_status(&app, |st| st.install_failed(e.to_string())),
            }
        }
        // Read both under the same lock as sign_in.
        let (config, token, server, generation) = {
            let config = shared.config.lock().unwrap();
            let server = config.server();
            (config.clone(), token(&config), server, shared.status.lock().unwrap().generation)
        };
        let root = if config.songs.is_some() { Some(PathBuf::new()) } else { config.folder.clone() };
        match (token, &root) {
            (None, _) => {
                // Logged out: nothing of the old session (token, the hub's last state) stays around
                syncer = None;
                round_status(&app, generation, Status::logged_out);
            }
            (Some(_), None) => round_status(&app, generation, |s| s.state = "setup".into()),
            (Some(_), Some(_)) if !config.ready && config.songs.is_none() => round_status(&app, generation, |s| s.state = "setup".into()),
            (Some(_), _) if config.paused => round_status(&app, generation, |s| s.state = "paused".into()),
            (Some(token), Some(folder)) => {
                let fresh = !matches!(&syncer, Some((s, f, t, _)) if *s == server && f == folder && *t == token);
                if fresh {
                    syncer = Some((server.clone(), folder.clone(), token.clone(), Syncer::new(HttpHub::new(&server, &token), folder, &index_dir(&app), config.account.as_deref().unwrap_or_default())));
                }
                let (_, _, _, s) = syncer.as_mut().unwrap();
                round_status(&app, generation, |st| st.state = "syncing".into());
                // Any setting changed in the popover (pause, folder, projects, logout) ends the round after the current
                // action; its kick starts the next one right away with the new settings
                let last_progress = Cell::new(None::<Instant>);
                let stop = || {
                    let changed = *shared.config.lock().unwrap() != config;
                    let status = shared.status.lock().unwrap();
                    changed || status.generation != generation || status.installing()
                };
                let progress = |p: &musichub_sync_core::run::Progress| {
                    // Every new file and its end show right away, its bytes in between a few times a second
                    if p.done > 0 && p.done != p.total && last_progress.get().is_some_and(|t| t.elapsed() < PROGRESS_EVERY) {
                        return;
                    }
                    last_progress.set(Some(Instant::now()));
                    round_status(&app, generation, |st| st.transfer = Some(p.into()));
                };
                let result = match &config.songs {
                    Some(songs) => s.songs(songs, config.folder.as_deref(), now(), stop, progress),
                    None => s.run(&config.excluded, now(), stop, progress),
                };
                {
                    let mut status = shared.status.lock().unwrap();
                    if let Err(Error::Io(e)) = &result {
                        status.install_failed(e.to_string());
                    }
                    if status.generation != generation {
                        syncer = None;
                        continue;
                    }
                    status.transfer = None;
                }
                let projects = s
                    .state()
                    .map(|state| state.projects.iter().map(Into::into).collect())
                    .unwrap_or_default();
                match result {
                    Ok(mut report) => {
                        notify(&app, &report.uploaded, &report.downloaded);
                        // Held until the status is set: a review stored meanwhile must not be checked against this round's files
                        let status = {
                            let current = shared.config.lock().unwrap();
                            if *current != config {
                                report.reviewed_tracks.clear();
                            }
                            let mut status = shared.status.lock().unwrap();
                            status.from_round(generation, |st| st.finish_round(report, projects, now()));
                            status.clone()
                        };
                        publish(&app, status);
                    }
                    Err(Error::Unauthorized) => {
                        let current = shared.config.lock().unwrap();
                        if shared.status.lock().unwrap().generation != generation {
                            continue;
                        }
                        if let Ok(entry) = keyring(&server) {
                            let _ = entry.delete_credential();
                        }
                        drop(current);
                        syncer = None;
                        round_status(&app, generation, Status::logged_out);
                    }
                    Err(Error::Network(message)) => round_status(&app, generation, |st| {
                        st.state = "offline".into();
                        st.message = Some(message);
                    }),
                    Err(e) => round_status(&app, generation, |st| {
                        st.state = "error".into();
                        st.message = Some(e.to_string());
                    }),
                }
            }
        }
        let _ = kicks.recv_timeout(ROUND);
        while kicks.try_recv().is_ok() {}
    }
}

fn notify(app: &AppHandle, uploaded: &[String], downloaded: &[String]) {
    let name = |path: &String| file_of(path).to_string();
    let show = |title: String, body: String| {
        let _ = app.notification().builder().title(title).body(body).show();
    };
    match uploaded {
        [] => {}
        [one] => show("Im Hub".into(), format!("{} ist hochgeladen", name(one))),
        many => show("Im Hub".into(), format!("{} Dateien hochgeladen", many.len())),
    }
    match downloaded {
        [] => {}
        [one] => show("Neu in deinem Ordner".into(), name(one)),
        many => show("Neu in deinem Ordner".into(), format!("{} Dateien", many.len())),
    }
}

// Looks for a newer release now and then; installing waits for the user, so a running bounce upload isn't cut off
fn update_loop(app: AppHandle) {
    thread::sleep(Duration::from_secs(10));
    loop {
        if let Some(update) = app.updater().ok().and_then(|u| tauri::async_runtime::block_on(u.check()).ok().flatten()) {
            let version = update.version.clone();
            let mut new = false;
            set_status(&app, |st| {
                if !st.installing() {
                    new = app.state::<Shared>().update.lock().unwrap().replace(update).is_none_or(|old| old.version != version);
                    if new {
                        st.update = Some(UpdateInfo { version: version.clone(), installing: false, error: None });
                    }
                }
            });
            if new {
                let _ = app.notification().builder().title("Update").body(format!("Music Hub Sync {version} ist da, installieren über das Music-Hub-Symbol")).show();
            }
        }
        thread::sleep(UPDATE_CHECK);
    }
}

fn kick(shared: &Shared) {
    let _ = shared.kick.send(());
}

// Every setting changes here: under the lock, saved, and the running round ends for one with the new settings
fn update_config(app: &AppHandle, shared: &Shared, f: impl FnOnce(&mut Config)) {
    let mut config = shared.config.lock().unwrap();
    f(&mut config);
    let saved = config.save(&config_file(app));
    let logged_out = config.email.is_none();
    drop(config);
    if logged_out {
        set_status(app, |_| {});
    } else if let Err(e) = saved {
        set_status(app, |st| {
            st.state = "error".into();
            st.message = Some(e.to_string());
        });
    }
    kick(shared);
}

#[tauri::command]
fn status(shared: State<Shared>, app: AppHandle) -> serde_json::Value {
    let config = shared.config.lock().unwrap();
    let status = shared.status.lock().unwrap().clone();
    serde_json::json!({
        "status": status,
        "server": config.server(),
        "email": config.email,
        "folder": config.folder.clone().unwrap_or_else(|| default_folder(&app)),
        "excluded": config.excluded,
        "songs": config.songs,
        "paused": config.paused,
        "version": env!("CARGO_PKG_VERSION"),
    })
}

// Starts the device login and polls in the background; the popover hears "status" when it's done
#[tauri::command(async)]
fn login_start(app: AppHandle, shared: State<Shared>) -> Result<serde_json::Value, String> {
    let server = shared.config.lock().unwrap().server();
    let code = login::start(&server).map_err(|e| e.to_string())?;
    open_web(&app, &code.verification_url);
    let polling = code.clone();
    thread::spawn(move || {
        for _ in 0..(600 / polling.poll_interval_seconds.max(1)) {
            thread::sleep(Duration::from_secs(polling.poll_interval_seconds.max(1)));
            match login::poll(&server, &polling) {
                Ok(None) => continue,
                Ok(Some(session)) => {
                    let shared = app.state::<Shared>();
                    let home = app.path().home_dir().unwrap_or_default();
                    let mut config = shared.config.lock().unwrap();
                    let saved = config.sign_in(session, &home, &config_file(&app), |credential| {
                        keyring(&server).and_then(|entry| entry.set_password(credential)).map_err(|e| e.to_string())
                    });
                    if saved.is_ok() {
                        shared.status.lock().unwrap().logged_out();
                    }
                    drop(config);
                    if let Err(e) = saved {
                        let _ = app.emit("login-failed", format!("Anmeldung nicht gespeichert: {e}"));
                    } else {
                        kick(&shared);
                    }
                    return;
                }
                // A lost connection, a hub hiccup or its poll limit doesn't end the login, the code stays valid
                Err(Error::Network(_)) => continue,
                Err(Error::Http(status, _)) if status >= 500 || status == 429 => continue,
                Err(e) => {
                    let _ = app.emit("login-failed", e.to_string());
                    return;
                }
            }
        }
        let _ = app.emit("login-failed", "Der Code ist abgelaufen".to_string());
    });
    // The device code stays here, the popover only shows what the user types
    Ok(serde_json::json!({ "userCode": code.user_code, "verificationUrl": code.verification_url }))
}

// Only web pages: the system opener would also run file paths, network shares and other schemes
fn open_web(app: &AppHandle, url: &str) {
    if url.starts_with("https://") || url.starts_with("http://") {
        let _ = app.opener().open_url(url, None::<&str>);
    }
}

#[tauri::command]
fn open_verification(app: AppHandle, url: String) {
    open_web(&app, &url);
}

// Finishes the setup or changes folder and projects later
#[tauri::command]
fn configure(app: AppHandle, shared: State<Shared>, folder: Option<PathBuf>, excluded: Option<Vec<String>>, paused: Option<bool>) {
    update_config(&app, &shared, |config| {
        // Only a folder chosen by the user finishes the setup, never a suggested one
        if let Some(folder) = folder.filter(|_| config.songs.is_none()) {
            config.folder = Some(folder);
            config.ready = true;
        }
        if let Some(excluded) = excluded {
            config.excluded = excluded;
        }
        if let Some(paused) = paused {
            config.paused = paused;
        }
    });
}

#[tauri::command(async)]
fn bind_song(app: AppHandle, shared: State<Shared>, mut song: Song) -> Result<(), String> {
    let mut next = shared.config.lock().unwrap().clone();
    let original = next.clone();
    let hub = hub(&shared)?;
    let state = hub.state().map_err(|e| e.to_string())?.unwrap_or_default();
    song.track(&state).map_err(|e| e.to_string())?;
    song.folder = song.folder.canonicalize().map_err(|e| e.to_string())?;
    song.choices.clear();
    song.since = None;
    next.bind(song.clone()).map_err(|e| e.to_string())?;
    let mut config = shared.config.lock().unwrap();
    if *config != original { return Err("Einstellungen geändert / Settings changed".into()); }
    song.prepare(&index_dir(&app), &hub.origin(), next.account.as_deref().unwrap_or_default()).map_err(|e| e.to_string())?;
    next.save(&config_file(&app)).map_err(|e| e.to_string())?;
    *config = next;
    shared.status.lock().unwrap().reviewed_tracks.clear();
    drop(config);
    kick(&shared);
    Ok(())
}

#[tauri::command]
fn review_song(app: AppHandle, shared: State<Shared>, song: Song, choices: Vec<musichub_sync_core::song::Choice>) -> Result<(), String> {
    let mut config = shared.config.lock().unwrap();
    let mut next = config.clone();
    next.review(&song, choices, &shared.status.lock().unwrap(), now())?;
    next.save(&config_file(&app)).map_err(|e| e.to_string())?;
    *config = next;
    shared.status.lock().unwrap().reviewed_tracks.clear();
    drop(config);
    kick(&shared);
    Ok(())
}

#[tauri::command]
fn unlink_song(app: AppHandle, shared: State<Shared>, track_id: String) -> Result<(), String> {
    let mut config = shared.config.lock().unwrap();
    let mut next = config.clone();
    if let Some(songs) = &mut next.songs {
        songs.retain(|s| s.track_id != track_id);
    }
    next.save(&config_file(&app)).map_err(|e| e.to_string())?;
    *config = next;
    shared.status.lock().unwrap().reviewed_tracks.clear();
    drop(config);
    kick(&shared);
    Ok(())
}

fn archive_error(error: Error) -> String {
    match error {
        Error::Unauthorized => "Bitte erneut anmelden / Please sign in again".into(),
        Error::Forbidden => "Keine Upload-Rechte / Upload denied".into(),
        Error::Full(_) => "Hub-Speicher voll / Hub storage full".into(),
        Error::Conflict(_) => "ZIP-Teile fehlen oder sind ungültig / Missing or invalid ZIP parts".into(),
        Error::Http(429, _) => "Tageslimit für Uploads erreicht / Daily upload limit reached".into(),
        Error::Http(404, _) => "Upload nicht verfügbar oder abgelaufen / Upload unavailable or expired".into(),
        Error::Http(status, _) => format!("Hub-Fehler / Hub error (HTTP {status})"),
        Error::Network(_) => "ZIP-Übertragung fehlgeschlagen / ZIP transfer failed".into(),
        Error::UnconfirmedArchive => "Keine Bestätigung vom Hub. Projekt vor erneutem Versuch prüfen / No confirmation from the hub. Check the project before retrying".into(),
        Error::Io(e) => e.to_string(),
    }
}

#[tauri::command(async)]
fn share_song(app: AppHandle, shared: State<Shared>, song: Song) -> Result<String, String> {
    let _guard = shared.sharing.try_lock().map_err(|_| "Upload läuft / Upload in progress")?;
    let config = shared.config.lock().unwrap().clone();
    if !config.songs.as_ref().is_some_and(|songs| songs.contains(&song)) {
        return Err("Unbekannter Song / Unknown song".into());
    }
    song.validate(&[], config.folder.as_deref()).map_err(|e| e.to_string())?;
    let hub = HttpHub::new(&config.server(), &token(&config).ok_or("Nicht angemeldet / Not signed in")?);
    let state = hub.state().map_err(|e| e.to_string())?.unwrap_or_default();
    if !song.track(&state).map_err(|e| e.to_string())?.0.can_upload {
        return Err("Keine Upload-Rechte / Upload denied".into());
    }
    song.index(&index_dir(&app), &hub.origin(), config.account.as_deref().unwrap_or_default()).map_err(|e| e.to_string())?;
    let (name, file) = snapshot::archive(&song.folder).map_err(|e| match e.kind() {
        std::io::ErrorKind::StorageFull => "Zu wenig Platz für das ZIP / Not enough space for the ZIP".to_string(),
        _ => e.to_string(),
    })?;
    if *shared.config.lock().unwrap() != config { return Err("Einstellungen geändert / Settings changed".into()); }
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    let result = hub.share(&song, &name, file);
    if size <= snapshot::SINGLE_UPLOAD_LIMIT {
        return result.map(|_| name).map_err(|e| e.to_string());
    }
    result.map_err(archive_error)?;
    Ok(format!("{name} · {:.0} MiB", size as f64 / 1048576.0))
}

// One project in or out; changed under the lock, so quick clicks never undo each other
#[tauri::command]
fn sync_project(app: AppHandle, shared: State<Shared>, id: String, sync: bool) {
    update_config(&app, &shared, |config| config.set_project(id, sync));
}

// The hub of the current session, for commands outside the sync round
fn hub(shared: &Shared) -> Result<HttpHub, String> {
    let config = shared.config.lock().unwrap();
    let token = token(&config).ok_or("Nicht angemeldet")?;
    Ok(HttpHub::new(&config.server(), &token))
}

// Projects to choose from during the setup, before the first round; off the main thread, a slow hub must not freeze the popover
#[tauri::command(async)]
fn projects(shared: State<Shared>) -> Result<Vec<ProjectInfo>, String> {
    let state = hub(&shared)?.state().map_err(|e| e.to_string())?.unwrap_or_default();
    Ok(state.projects.iter().map(Into::into).collect())
}

#[tauri::command(async)]
fn activity(shared: State<Shared>) -> Result<serde_json::Value, String> {
    hub(&shared)?.activity(8).map_err(|e| e.to_string())
}

#[tauri::command]
fn open_folder(app: AppHandle, shared: State<Shared>, path: Option<String>) {
    let config = shared.config.lock().unwrap();
    if let Some(songs) = &config.songs {
        if let Some(song) = songs.iter().find(|s| Some(&s.track_id) == path.as_ref()) {
            let _ = app.opener().open_path(song.folder.to_string_lossy(), None::<&str>);
        }
        return;
    }
    let folder = config.folder.clone().unwrap_or_else(|| default_folder(&app));
    // Not created here: an empty folder in place of a moved or unmounted one would look like every file deleted
    let target = match path {
        // Only folders inside the sync folder
        Some(p) if Path::new(&p).components().all(|c| matches!(c, Component::Normal(_))) => folder.join(p),
        Some(_) => return,
        None => folder,
    };
    let _ = app.opener().open_path(target.to_string_lossy(), None::<&str>);
}

#[tauri::command]
fn open_hub(app: AppHandle, shared: State<Shared>, path: Option<String>) {
    let server = shared.config.lock().unwrap().server();
    // Only pages of the hub: a path not starting with '/' could change the host ("@other.example")
    let path = path.unwrap_or_default();
    if path.is_empty() || path.starts_with('/') {
        open_web(&app, &format!("{server}{path}"));
    }
}

#[tauri::command]
fn logout(app: AppHandle, shared: State<Shared>) {
    update_config(&app, &shared, |config| {
        let server = config.server();
        let token = token(config);
        if let Ok(entry) = keyring(&server) {
            let _ = entry.delete_credential();
        }
        if let Some(token) = token {
            // Away from the main thread: an unreachable hub must not freeze the popover; the session is gone here either way
            thread::spawn(move || {
                let _ = HttpHub::new(&server, &token).logout();
            });
        }
        config.email = None;
        shared.status.lock().unwrap().logged_out();
    });
}

#[tauri::command]
fn install_update(app: AppHandle, shared: State<Shared>) {
    set_status(&app, Status::request_install);
    kick(&shared);
}

#[tauri::command]
fn quit(app: AppHandle) {
    app.exit(0);
}

fn serve_cli(app: AppHandle) -> std::io::Result<()> {
    let listener = cli::listen(&cli::directory()?)?;
    let file = app.path().app_config_dir().map_err(|e| std::io::Error::other(e.to_string()))?.join("config.json");
    let dir = app.path().app_data_dir().map_err(|e| std::io::Error::other(e.to_string()))?;
    let shared = app.state::<Shared>();
    cli::serve_connections(listener.incoming(), |command| {
        state::control(command, &shared.config, &shared.status, &file, &dir, &shared.kick, |config| {
            let token = token(config).ok_or("Nicht angemeldet / Not signed in")?;
            Ok(HttpHub::new(&config.server(), &token))
        }, now)
    })
}

fn toggle_popover(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        if window.is_visible().unwrap_or(false) {
            let _ = window.hide();
        } else {
            let _ = window.move_window(if cfg!(target_os = "windows") { Position::TrayBottomCenter } else { Position::TrayCenter });
            let _ = window.show();
            let _ = window.set_focus();
            let _ = app.emit("opened", ());
        }
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let (kick_tx, kick_rx) = mpsc::channel();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| toggle_popover(app)))
        .plugin(tauri_plugin_positioner::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, None))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(tauri::generate_handler![
            status,
            login_start,
            open_verification,
            configure,
            bind_song,
            review_song,
            unlink_song,
            share_song,
            sync_project,
            projects,
            activity,
            open_folder,
            open_hub,
            logout,
            install_update,
            quit
        ])
        .setup(move |app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let handle = app.handle().clone();
            let config = load_config(&handle);
            // Sessions from before the per-server entries can't tell their hub: drop them, one more login
            if let Ok(old) = keyring::Entry::new(KEYRING_SERVICE, "session") {
                let _ = old.delete_credential();
            }
            let first_run = (!config.ready && config.songs.is_none()) || token(&config).is_none();
            app.manage(Shared { config: Mutex::new(config), status: Mutex::new(Status::default()), kick: kick_tx, update: Mutex::new(None), sharing: Mutex::new(()) });

            // A template icon follows the menu bar's colours on macOS; elsewhere the light wave suits dark panels
            let icon = if cfg!(target_os = "macos") {
                Image::from_bytes(include_bytes!("../icons/tray.png"))?
            } else {
                Image::from_bytes(include_bytes!("../icons/tray-light.png"))?
            };
            let menu = Menu::with_items(app, &[&MenuItem::with_id(app, "open", "Öffnen", true, None::<&str>)?, &MenuItem::with_id(app, "quit", "Beenden", true, None::<&str>)?])?;
            TrayIconBuilder::with_id("main")
                .icon(icon)
                .icon_as_template(cfg!(target_os = "macos"))
                .tooltip("Music Hub")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "quit" => app.exit(0),
                    _ => toggle_popover(app),
                })
                .on_tray_icon_event(|tray, event| {
                    tauri_plugin_positioner::on_tray_event(tray.app_handle(), &event);
                    if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                        toggle_popover(tray.app_handle());
                    }
                })
                .build(app)?;

            if let Some(window) = app.get_webview_window("main") {
                let popover = window.clone();
                window.on_window_event(move |event| {
                    // A popover closes when you click elsewhere, except during the setup
                    if let WindowEvent::Focused(false) = event {
                        let state = popover.app_handle().state::<Shared>().status.lock().unwrap().state.clone();
                        if state != "login" && state != "setup" {
                            let _ = popover.hide();
                        }
                    }
                });
                if first_run {
                    let _ = window.center();
                    let _ = window.show();
                }
            }

            let updates = handle.clone();
            let control = handle.clone();
            thread::spawn(move || {
                if let Err(e) = serve_cli(control) {
                    eprintln!("CLI unavailable: {e}");
                }
            });
            thread::spawn(move || sync_loop(handle, kick_rx));
            thread::spawn(move || update_loop(updates));
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running Music Hub Sync");
}
