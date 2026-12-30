use std::path::{Path, PathBuf};

use musichub_sync_core::cli::{Command, Reply};
use musichub_sync_core::layout::{file_of, folder_of, STEMS, VERSIONS};
use musichub_sync_core::login::Session;
use musichub_sync_core::plan::SkipReason;
use musichub_sync_core::remote;
use musichub_sync_core::song::Song;
use musichub_sync_core::run::{Problem, Progress, Report};
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    server: Option<String>,
    pub folder: Option<PathBuf>,
    pub songs: Option<Vec<Song>>,
    pub email: Option<String>,
    // Whose folder it is; stays after a logout, so another account gets a folder of its own
    pub account: Option<String>,
    pub excluded: Vec<String>,
    pub paused: bool,
    // Set once the user went through the setup
    pub ready: bool,
}

impl Config {
    pub fn set_project(&mut self, id: String, sync: bool) {
        self.excluded.retain(|e| *e != id);
        if !sync {
            self.excluded.push(id);
        }
    }

    pub fn control(&mut self, command: Command, status: &Status, file: &Path, kick: &std::sync::mpsc::Sender<()>) -> Reply {
        let ready = !status.installing() && !matches!(status.state.as_str(), "" | "login" | "setup");
        let mut next;
        match command {
            Command::Status => return Ok(serde_json::json!({
                "state": status.state,
                "paused": self.paused,
                "lastSync": status.last_sync,
                "problems": status.problems.len(),
                "busy": status.busy,
                "songMode": self.songs.is_some(),
                "projects": status.projects.iter().map(|p| &p.id).collect::<Vec<_>>(),
                "excluded": self.excluded,
            })),
            _ if !ready => return Err("App nicht bereit / App not ready".into()),
            Command::Sync if self.paused => return Err("Abgleich pausiert / Sync paused".into()),
            Command::Sync => {
                kick.send(()).map_err(|_| "Abgleich nicht verfügbar / Sync unavailable")?;
                return Ok(serde_json::json!({"queued": true}));
            }
            Command::Pause | Command::Resume => {
                next = self.clone();
                next.paused = matches!(command, Command::Pause);
            }
            Command::Project { id, sync } => {
                if self.songs.is_some() {
                    return Err("Song-Modus aktiv / Song mode active".into());
                }
                let known = self.excluded.contains(&id) || status.projects.iter().any(|p| p.id == id);
                if id.is_empty() || (!known && (sync || status.last_sync.is_some())) {
                    return Err("Projekt unbekannt / Unknown project".into());
                }
                next = self.clone();
                next.set_project(id, sync);
            }
        }
        next.save(file).map_err(|e| e.to_string())?;
        *self = next;
        let _ = kick.send(());
        Ok(serde_json::json!({"paused": self.paused, "excluded": self.excluded}))
    }

    pub fn save(&self, file: &Path) -> std::io::Result<()> {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = file.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(tmp, file)
    }

    // Only the keyring holds the token. A session without a matching account requires a fresh login.
    pub fn verified_token(&self, credential: &str) -> Option<String> {
        let (account, token): (String, String) = serde_json::from_str(credential).ok()?;
        (self.account.as_ref()? == &account && self.email.as_ref()?.to_lowercase() == account).then_some(token)
    }

    pub fn sign_in(&mut self, session: Session, home: &Path, file: &Path, store: impl FnOnce(&str) -> Result<(), String>) -> Result<(), String> {
        let mut next = self.clone();
        let account = session.user.email.to_lowercase();
        if self.account.as_ref() != Some(&account) {
            if self.account.is_some() || self.folder.is_some() {
                let parent = self.folder.as_deref().and_then(Path::parent).unwrap_or(home);
                next.folder = Some(parent.join(format!("Music Hub ({account})")));
            }
            next.songs = None;
            next.excluded.clear();
            next.ready = false;
        }
        let credential = serde_json::to_string(&(&account, &session.token)).unwrap();
        next.account = Some(account);
        next.email = Some(session.user.email);
        next.save(file).map_err(|e| e.to_string())?;
        store(&credential)?;
        *self = next;
        Ok(())
    }

    pub fn bind(&mut self, song: Song) -> std::io::Result<()> {
        song.validate(self.songs.as_deref().unwrap_or_default(), self.folder.as_deref())?;
        self.server = Some(self.server());
        self.songs.get_or_insert_default().push(song);
        self.ready = false;
        Ok(())
    }

    pub fn review(&mut self, song: &Song, choices: Vec<musichub_sync_core::song::Choice>, status: &Status, now: u64) -> Result<(), String> {
        let binding = self.songs.iter_mut().flatten().find(|s| *s == song).ok_or("Song geändert / Song changed")?;
        let pending: Vec<_> = status.pending.iter().filter(|c| c.track_id == song.track_id).collect();
        let same_files = pending.len() == choices.len() && pending.iter().zip(&choices).all(|(p, c)| {
            let allowed = p.kind == c.kind || c.kind.is_none() || p.kind.is_none() && !p.path.contains('/');
            p.track_id == c.track_id && p.path == c.path && p.hash == c.hash && allowed
        });
        if !matches!(status.state.as_str(), "synced" | "attention") || !status.reviewed_tracks.contains(&song.track_id) || !same_files {
            return Err("Auswahl geändert / Selection changed".into());
        }
        binding.since.get_or_insert(now);
        binding.choices.retain(|old| !choices.iter().any(|c| c.path == old.path));
        binding.choices.extend(choices);
        Ok(())
    }

    pub fn server(&self) -> String {
        self.server.clone().unwrap_or_else(|| std::env::var("MUSICHUB_URL").unwrap_or_else(|_| "https://hub.pleasance.org".into()))
    }
}

#[derive(Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ProjectInfo {
    pub id: String,
    pub name: String,
    pub tracks: usize,
    pub choices: Vec<(String, String)>,
    pub bytes: u64,
}

impl From<&remote::Project> for ProjectInfo {
    fn from(p: &remote::Project) -> Self {
        ProjectInfo {
            id: p.id.clone(),
            name: p.name.clone(),
            tracks: p.tracks.len(),
            choices: p.tracks.iter().map(|t| (t.id.clone(), t.name.clone())).collect(),
            bytes: p.tracks.iter().map(|t| t.versions.iter().map(|v| v.file_size).sum::<u64>() + t.stems.iter().map(|s| s.file_size).sum::<u64>()).sum(),
        }
    }
}

#[derive(Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    // Ignore late progress and results from a session that already ended.
    #[serde(skip)]
    pub generation: u64,
    // login | setup | synced | syncing | attention | paused | offline | error
    pub state: String,
    pub message: Option<String>,
    pub last_sync: Option<u64>,
    pub busy: usize,
    // The up- or download under way
    pub transfer: Option<TransferInfo>,
    pub reviewed_tracks: Vec<String>,
    pub pending: Vec<musichub_sync_core::song::Choice>,
    pub problems: Vec<Problem>,
    pub projects: Vec<ProjectInfo>,
    pub update: Option<UpdateInfo>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub version: String,
    pub installing: bool,
    pub error: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferInfo {
    pub name: String,
    pub upload: bool,
    // None when the size isn't known
    pub percent: Option<u64>,
    pub total: u64,
    pub file: usize,
    pub files: usize,
}

impl From<&Progress> for TransferInfo {
    fn from(p: &Progress) -> Self {
        let percent = (p.total > 0).then(|| (p.done * 100 / p.total).min(100));
        TransferInfo { name: file_of(&p.path).to_string(), upload: p.upload, percent, total: p.total, file: p.file, files: p.files }
    }
}

impl Status {
    pub fn finish_round(&mut self, report: Report, projects: Vec<ProjectInfo>, now: u64) {
        let mut problems = report.problems;
        self.reviewed_tracks = report.reviewed_tracks;
        self.pending = report.pending;
        if !self.pending.is_empty() {
            problems.push(Problem { path: "Songs".into(), message: format!("{} Dateien prüfen / Review files", self.pending.len()) });
        }
        problems.extend(report.skipped.iter().filter_map(|(path, reason)| {
            let message = match reason {
                SkipReason::NoUploadRights => "Keine Upload-Rechte in diesem Projekt, die Datei bleibt lokal",
                SkipReason::Collision => "Mehrere Namen passen zu diesem Pfad, er bleibt außen vor",
                SkipReason::Unreadable => "Lokale Kopie nicht lesbar, die Datei im Hub bleibt erhalten",
                SkipReason::LocalOnly => "Deine Fassung, bleibt lokal",
                SkipReason::Unplaced if !path.contains('/') => "Liegt in keinem Projektordner, leg die Datei in einen, dann geht sie hoch",
                SkipReason::Unplaced => {
                    if path.matches('/').count() == 3 && file_of(path).contains('#') {
                        return Some(Problem { path: path.clone(), message: "Songordner in Einstellungen verknüpfen / Link song folder in Settings".into() });
                    }
                    let track = folder_of(folder_of(path));
                    return Some(Problem { path: path.clone(), message: format!("→ {track}/{STEMS}/ · {track}/{VERSIONS}/") });
                }
                SkipReason::NotAudio | SkipReason::Busy => return None,
            };
            Some(Problem { path: path.clone(), message: message.into() })
        }));
        self.state = if report.busy > 0 {
            "syncing"
        } else if problems.is_empty() {
            "synced"
        } else {
            "attention"
        }.into();
        self.message = None;
        self.last_sync = Some(now);
        self.busy = report.busy;
        self.problems = problems;
        self.projects = projects;
    }

    pub fn logged_out(&mut self) {
        *self = Self { generation: self.generation + 1, state: "login".into(), update: self.update.take(), ..Self::default() };
    }

    pub fn from_round(&mut self, generation: u64, apply: impl FnOnce(&mut Self)) {
        if self.generation == generation {
            apply(self);
        }
    }

    pub fn installing(&self) -> bool {
        self.update.as_ref().is_some_and(|u| u.installing)
    }

    pub fn request_install(&mut self) {
        if let Some(update) = &mut self.update {
            update.error = None;
            update.installing = true;
        }
    }

    pub fn install_failed(&mut self, error: String) {
        if let Some(update) = self.update.as_mut().filter(|u| u.installing) {
            update.installing = false;
            update.error = Some(error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use musichub_sync_core::login::User;

    #[test]
    fn existing_mirror_stays_active_until_explicit_link_and_account_switch_clears_links() {
        let mut config: Config = serde_json::from_str(r#"{"folder":"Mirror","excluded":[],"paused":false,"ready":true,"account":"a"}"#).unwrap();
        assert!(config.ready && config.songs.is_none());
        let dir = std::env::temp_dir().join(format!("sync-binding-{}", std::process::id()));
        for name in [STEMS, VERSIONS] { std::fs::create_dir_all(dir.join(name)).unwrap(); }
        let song = Song { folder: dir.canonicalize().unwrap(), project_id: "p".into(), track_id: "t".into(), ..Default::default() };
        config.bind(song.clone()).unwrap();
        assert!(!config.ready && config.folder == Some("Mirror".into()));
        assert!(config.bind(song.clone()).is_err());
        let choice = musichub_sync_core::song::Choice { track_id: "t".into(), path: "Extra.wav".into(), hash: "a".into(), kind: None };
        let mut status = Status::default();
        assert!(config.review(&song, vec![], &status, 2).is_err());
        status.finish_round(Report { reviewed_tracks: vec!["t".into()], pending: vec![choice.clone()], ..Report::default() }, vec![], 1);
        assert!(config.review(&song, vec![], &status, 2).is_err());
        let changed = musichub_sync_core::song::Choice { hash: "b".into(), ..choice.clone() };
        assert!(config.review(&song, vec![changed], &status, 2).is_err());
        config.review(&song, vec![choice], &status, 2).unwrap();
        let file = dir.join("config.json");
        config.sign_in(session("b"), &dir, &file, |_| Ok(())).unwrap();
        assert!(config.songs.is_none() && !config.ready);
        std::fs::remove_file(file).unwrap();
        for name in [STEMS, VERSIONS] { std::fs::remove_dir(dir.join(name)).unwrap(); }
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn regression_skipped_wavs_and_failed_uploads_never_show_all_synced() {
        let mut status = Status::default();
        let path = "Band/Song/Bounces/Bass.wav".to_string();
        let skipped = vec![(path.clone(), SkipReason::Unplaced)];
        status.finish_round(Report { skipped, ..Report::default() }, vec![], 1);
        assert_eq!(status.state, "attention");
        assert_eq!(status.problems[0].path, path);
        assert!(status.problems[0].message.contains("Band/Song/Stems/"));

        let problems = vec![Problem { path, message: "Upload failed".into() }];
        status.finish_round(Report { problems, ..Report::default() }, vec![], 2);
        assert_eq!(status.state, "attention");

        let skipped = vec![("notes.txt".into(), SkipReason::NotAudio)];
        status.finish_round(Report { skipped, ..Report::default() }, vec![], 3);
        assert_eq!(status.state, "synced");
        assert!(status.problems.is_empty());
    }

    fn session(email: &str) -> Session {
        Session { user: User { name: String::new(), email: email.into() }, token: "test-session".into() }
    }

    #[test]
    fn regression_restart_never_pairs_a_new_session_with_the_previous_folder() {
        let dir = std::env::temp_dir().join(format!("sync-config-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("config.json");
        let mut config = Config {
            account: Some("a@example.org".into()), email: Some("a@example.org".into()), ready: true,
            folder: Some(dir.join("A")), excluded: vec!["a".into()], ..Config::default()
        };
        config.save(&file).unwrap();
        let old: Config = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert!(config.sign_in(session("B@example.org"), &dir, &file.join("bad"), |_| panic!("unexpected write")).is_err());
        assert!(config == old);
        let mut stored = String::new();
        config.sign_in(session("B@example.org"), &dir, &file, |value| {
            stored = value.into();
            Ok(())
        }).unwrap();
        let saved = std::fs::read_to_string(&file).unwrap();
        assert!(!saved.contains("test-session"));
        let mut restarted: Config = serde_json::from_str(&saved).unwrap();
        assert!(!restarted.ready && restarted.excluded.is_empty());
        assert_ne!(restarted.folder, old.folder);
        assert!(old.verified_token(&stored).is_none());
        assert!(restarted.verified_token("unbound").is_none());
        assert_eq!(restarted.verified_token(&stored).as_deref(), Some("test-session"));
        restarted.email = None;
        assert!(restarted.verified_token(&stored).is_none());
        std::fs::remove_file(file).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn regression_offline_after_account_switch_exposes_no_previous_project_or_problem() {
        let mut status = Status {
            projects: vec![ProjectInfo::default()],
            problems: vec![Problem { path: "old.wav".into(), message: "old".into() }],
            last_sync: Some(1), busy: 1,
            update: Some(UpdateInfo { version: "2".into(), installing: false, error: None }),
            ..Status::default()
        };
        status.request_install();
        let generation = status.generation;
        status.logged_out();
        status.from_round(generation, |s| s.projects.push(ProjectInfo::default()));
        status.state = "offline".into();
        assert!(status.projects.is_empty() && status.problems.is_empty());
        assert!(status.last_sync.is_none() && status.busy == 0);
        assert!(status.installing());
        status.install_failed("disk".into());
        assert!(!status.installing());
    }
}
