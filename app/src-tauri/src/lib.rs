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
use musichub_sync_core::plan::SkipReason;
use musichub_sync_core::remote;
use musichub_sync_core::run::{Problem, Progress, Syncer};
use serde::{Deserialize, Serialize};
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;
use tauri_plugin_positioner::{Position, WindowExt};
use tauri_plugin_updater::{Update, UpdaterExt};

const DEFAULT_SERVER: &str = "https://hub.pleasance.org";
const ROUND: Duration = Duration::from_secs(20);
const KEYRING_SERVICE: &str = "org.pleasance.musichubsync";
const UPDATE_CHECK: Duration = Duration::from_secs(6 * 60 * 60);
// A few updates a second are enough for the progress bar
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

#[derive(Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Config {
    server: Option<String>,
    folder: Option<PathBuf>,
    email: Option<String>,
    // Whose folder it is; stays after a logout, so another account gets a folder of its own
    account: Option<String>,
    excluded: Vec<String>,
    paused: bool,
    // Set once the user went through the setup
    ready: bool,
}

impl Config {
    fn server(&self) -> String {
        self.server.clone().unwrap_or_else(|| std::env::var("MUSICHUB_URL").unwrap_or_else(|_| DEFAULT_SERVER.into()))
    }
}

#[derive(Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct ProjectInfo {
    id: String,
    name: String,
    tracks: usize,
    bytes: u64,
}

impl From<&remote::Project> for ProjectInfo {
    fn from(p: &remote::Project) -> Self {
        ProjectInfo {
            id: p.id.clone(),
            name: p.name.clone(),
            tracks: p.tracks.len(),
            bytes: p.tracks.iter().map(|t| t.versions.iter().map(|v| v.file_size).sum::<u64>() + t.stems.iter().map(|s| s.file_size).sum::<u64>()).sum(),
        }
    }
}

#[derive(Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct Status {
    // login | setup | synced | syncing | paused | offline | error
    state: String,
    message: Option<String>,
    last_sync: Option<u64>,
    busy: usize,
    // The up- or download under way
    transfer: Option<TransferInfo>,
    problems: Vec<Problem>,
    projects: Vec<ProjectInfo>,
    update: Option<UpdateInfo>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateInfo {
    version: String,
    installing: bool,
    error: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TransferInfo {
    name: String,
    upload: bool,
    // None when the size isn't known
    percent: Option<u64>,
    total: u64,
    file: usize,
    files: usize,
}

impl From<&Progress> for TransferInfo {
    fn from(p: &Progress) -> Self {
        let percent = (p.total > 0).then(|| (p.done * 100 / p.total).min(100));
        TransferInfo { name: file_of(&p.path).to_string(), upload: p.upload, percent, total: p.total, file: p.file, files: p.files }
    }
}

struct Shared {
    config: Mutex<Config>,
    status: Mutex<Status>,
    kick: Sender<()>,
    // A newer release, waiting for the user to install it
    update: Mutex<Option<Update>>,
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

fn save_config(app: &AppHandle, config: &Config) {
    let file = config_file(app);
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(file, serde_json::to_vec_pretty(config).unwrap_or_default());
}

// One entry per server, so a session never goes to a hub it didn't come from
fn keyring(server: &str) -> Option<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, server).ok()
}

fn token(server: &str) -> Option<String> {
    keyring(server)?.get_password().ok()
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
    update_tray(app, &status);
    let _ = app.emit("status", status);
}

fn update_tray(app: &AppHandle, status: &Status) {
    if let Some(tray) = app.tray_by_id("main") {
        let tooltip = match status.state.as_str() {
            "synced" => "Music Hub: alles synchron".to_string(),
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
        // Read under one lock: a login changes session and account together, a round never pairs one account's folder with another's session
        let shared = app.state::<Shared>();
        let (config, token) = {
            let config = shared.config.lock().unwrap();
            let token = token(&config.server());
            (config.clone(), token)
        };
        let server = config.server();
        match (token, &config.folder) {
            (None, _) => {
                // Logged out: nothing of the old session (token, the hub's last state) stays around
                syncer = None;
                set_status(&app, |s| s.state = "login".into());
            }
            (Some(_), None) => set_status(&app, |s| s.state = "setup".into()),
            (Some(_), Some(_)) if !config.ready => set_status(&app, |s| s.state = "setup".into()),
            (Some(_), _) if config.paused => set_status(&app, |s| s.state = "paused".into()),
            (Some(token), Some(folder)) => {
                let fresh = !matches!(&syncer, Some((s, f, t, _)) if *s == server && f == folder && *t == token);
                if fresh {
                    syncer = Some((server.clone(), folder.clone(), token.clone(), Syncer::new(HttpHub::new(&server, &token), folder, &index_dir(&app), config.account.as_deref().unwrap_or_default())));
                }
                let (_, _, _, s) = syncer.as_mut().unwrap();
                set_status(&app, |st| st.state = "syncing".into());
                // Any setting changed in the popover (pause, folder, projects, logout) ends the round after the current
                // action; its kick starts the next one right away with the new settings
                let last_progress = Cell::new(None::<Instant>);
                let result = s.run(
                    &config.excluded,
                    now(),
                    || *app.state::<Shared>().config.lock().unwrap() != config,
                    |p| {
                        // Every new file and its end show right away, its bytes in between a few times a second
                        if p.done > 0 && p.done != p.total && last_progress.get().is_some_and(|t| t.elapsed() < PROGRESS_EVERY) {
                            return;
                        }
                        last_progress.set(Some(Instant::now()));
                        set_status(&app, |st| st.transfer = Some(p.into()));
                    },
                );
                // Each outcome below sends the status on; the round's transfers are over
                app.state::<Shared>().status.lock().unwrap().transfer = None;
                let projects = s
                    .state()
                    .map(|state| state.projects.iter().map(Into::into).collect())
                    .unwrap_or_default();
                match result {
                    Ok(report) => {
                        notify(&app, &report.uploaded, &report.downloaded);
                        let mut problems = report.problems;
                        problems.extend(report.skipped.iter().filter_map(|(path, reason)| {
                            let message = match reason {
                                SkipReason::NoUploadRights => "Keine Upload-Rechte in diesem Projekt, die Datei bleibt lokal",
                                SkipReason::Collision => "Im Hub heißt mehr als eins so, dieser Pfad bleibt außen vor",
                                SkipReason::LocalOnly => "Deine Fassung, bleibt lokal",
                                SkipReason::Unplaced if !path.contains('/') => "Liegt in keinem Projektordner, leg die Datei in einen, dann geht sie hoch",
                                _ => return None,
                            };
                            Some(Problem { path: path.clone(), message: message.into() })
                        }));
                        set_status(&app, |st| {
                            st.state = if report.busy > 0 { "syncing".into() } else { "synced".into() };
                            st.message = None;
                            st.last_sync = Some(now());
                            st.busy = report.busy;
                            st.problems = problems;
                            st.projects = projects;
                        });
                    }
                    Err(Error::Unauthorized) => {
                        if let Some(entry) = keyring(&server) {
                            let _ = entry.delete_credential();
                        }
                        syncer = None;
                        set_status(&app, |st| st.state = "login".into());
                    }
                    Err(Error::Network(message)) => set_status(&app, |st| {
                        st.state = "offline".into();
                        st.message = Some(message);
                    }),
                    Err(e) => set_status(&app, |st| {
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
            let new = app.state::<Shared>().update.lock().unwrap().replace(update).is_none_or(|old| old.version != version);
            if new {
                let _ = app.notification().builder().title("Update").body(format!("Music Hub Sync {version} ist da, installieren über das Music-Hub-Symbol")).show();
                set_status(&app, |st| st.update = Some(UpdateInfo { version, installing: false, error: None }));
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
    let config = {
        let mut config = shared.config.lock().unwrap();
        f(&mut config);
        config.clone()
    };
    save_config(app, &config);
    kick(shared);
}

#[tauri::command]
fn status(shared: State<Shared>, app: AppHandle) -> serde_json::Value {
    let config = shared.config.lock().unwrap().clone();
    let status = shared.status.lock().unwrap().clone();
    serde_json::json!({
        "status": status,
        "server": config.server(),
        "email": config.email,
        "folder": config.folder.unwrap_or_else(|| default_folder(&app)),
        "excluded": config.excluded,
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
                    let mut failed = None;
                    update_config(&app, &app.state::<Shared>(), |config| {
                        // Under the config lock, with the account below: the sync loop reads both together
                        if let Err(e) = keyring::Entry::new(KEYRING_SERVICE, &server).and_then(|entry| entry.set_password(&session.token)) {
                            // No stored session: keep the account as it was and tell the user instead of a silent return to the login
                            failed = Some(format!("Anmeldung nicht gespeichert: {e}"));
                            return;
                        }
                        let account = session.user.email.to_lowercase();
                        if config.account.as_ref().is_some_and(|a| *a != account) {
                            // Another account: the setup asks again, suggesting a folder next to the old one
                            let parent = config.folder.as_deref().and_then(Path::parent).map(Path::to_path_buf).unwrap_or_else(|| app.path().home_dir().unwrap_or_default());
                            config.folder = Some(parent.join(format!("Music Hub ({account})")));
                            config.excluded.clear();
                            config.ready = false;
                        }
                        config.account = Some(account);
                        config.email = Some(session.user.email);
                    });
                    if let Some(e) = failed {
                        let _ = app.emit("login-failed", e);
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
        if let Some(folder) = folder {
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

// One project in or out; changed under the lock, so quick clicks never undo each other
#[tauri::command]
fn sync_project(app: AppHandle, shared: State<Shared>, id: String, sync: bool) {
    update_config(&app, &shared, |config| {
        config.excluded.retain(|e| *e != id);
        if !sync {
            config.excluded.push(id);
        }
    });
}

// The hub of the current session, for commands outside the sync round
fn hub(shared: &Shared) -> Result<HttpHub, String> {
    let server = shared.config.lock().unwrap().server();
    let token = token(&server).ok_or("Nicht angemeldet")?;
    Ok(HttpHub::new(&server, &token))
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
fn sync_now(shared: State<Shared>) {
    kick(&shared);
}

#[tauri::command]
fn open_folder(app: AppHandle, shared: State<Shared>, path: Option<String>) {
    let folder = shared.config.lock().unwrap().folder.clone().unwrap_or_else(|| default_folder(&app));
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
        let token = token(&server);
        if let Some(entry) = keyring(&server) {
            let _ = entry.delete_credential();
        }
        if let Some(token) = token {
            // Away from the main thread: an unreachable hub must not freeze the popover; the session is gone here either way
            thread::spawn(move || {
                let _ = HttpHub::new(&server, &token).logout();
            });
        }
        config.email = None;
    });
}

// Downloads and installs the waiting release, then starts the new version
#[tauri::command]
fn install_update(app: AppHandle, shared: State<Shared>) {
    let Some(update) = shared.update.lock().unwrap().clone() else { return };
    set_status(&app, |st| st.update = Some(UpdateInfo { version: update.version.clone(), installing: true, error: None }));
    thread::spawn(move || match tauri::async_runtime::block_on(update.download_and_install(|_, _| {}, || {})) {
        Ok(()) => app.restart(),
        Err(e) => set_status(&app, |st| st.update = Some(UpdateInfo { version: update.version.clone(), installing: false, error: Some(e.to_string()) })),
    });
}

#[tauri::command]
fn quit(app: AppHandle) {
    app.exit(0);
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
            sync_project,
            projects,
            activity,
            sync_now,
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
            let first_run = !config.ready || token(&config.server()).is_none();
            app.manage(Shared { config: Mutex::new(config), status: Mutex::new(Status::default()), kick: kick_tx, update: Mutex::new(None) });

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
            thread::spawn(move || sync_loop(handle, kick_rx));
            thread::spawn(move || update_loop(updates));
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running Music Hub Sync");
}
