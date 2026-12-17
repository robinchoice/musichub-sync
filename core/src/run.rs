// One sync round: fetch the hub's state, scan the folder, plan, carry the plan out, keep the index.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::hub::{Error, Hub, Result};
use crate::layout::{aside_path, file_of, folder_of, safe_name, stem_file, stem_name, version_file, VERSIONS};
use crate::index::{self, Change};
use crate::plan::{plan, Action, IndexEntry, Kind, ProjectRef, SkipReason, TrackRef};
use crate::{remote, scan};

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Problem {
    pub path: String,
    pub message: String,
}

#[derive(Debug, Default, Clone)]
pub struct Report {
    pub uploaded: Vec<String>,
    pub downloaded: Vec<String>,
    pub problems: Vec<Problem>,
    // Files still being written; they go up in a later round
    pub busy: usize,
    pub skipped: Vec<(String, SkipReason)>,
}

// Where the transfer under way stands, for a progress bar
#[derive(Debug, Clone, PartialEq)]
pub struct Progress {
    pub path: String,
    pub upload: bool,
    pub done: u64,
    // 0 when the size isn't known
    pub total: u64,
    // Its place among the round's transfers, counted from 1
    pub file: usize,
    pub files: usize,
}

pub struct Syncer<H: Hub> {
    pub hub: H,
    root: PathBuf,
    index_file: PathBuf,
    // Whose folder this is, e.g. the email; the index is bound to it
    account: String,
    // The last state the hub sent; it answers "unchanged" without one
    state: Option<remote::State>,
    hashed: scan::Hashed,
}

impl<H: Hub> Syncer<H> {
    // The index lives in `index_dir`, one file per hub and folder
    pub fn new(hub: H, root: &Path, index_dir: &Path, account: &str) -> Self {
        let index_file = index::file_for(index_dir, &hub.origin(), root);
        // The single index.json from before becomes this folder's only if hub and folder match; another folder's stays for it
        let legacy = index_dir.join("index.json");
        if !index_file.exists() && index::is_for(&legacy, &hub.origin(), root) {
            let _ = fs::rename(&legacy, &index_file);
        }
        Syncer { hub, root: root.into(), index_file, account: account.into(), state: None, hashed: scan::Hashed::new() }
    }

    pub fn state(&self) -> Option<&remote::State> {
        self.state.as_ref()
    }

    // Projects in `excluded` stay out: neither their files nor the hub's are touched.
    // `stop` is asked before every action; once it says yes the round ends there, like after a lost connection.
    // `progress` hears about every up- and download while it runs
    pub fn run(&mut self, excluded: &[String], now: u64, stop: impl Fn() -> bool, progress: impl Fn(&Progress)) -> Result<Report> {
        if let Some(state) = self.hub.state()? {
            self.state = Some(state);
        }
        let Some(full) = self.state.clone() else { return Err(Error::Network("Kein Stand vom Hub".into())) };
        let mut entries: Vec<IndexEntry> = index::load(&self.index_file, &self.hub.origin(), &self.account, &self.root)?;
        // Folders compare without case, like the file systems of macOS and Windows
        let mut excluded_dirs: Vec<String> = full.projects.iter().filter(|p| excluded.contains(&p.id)).map(|p| safe_name(&p.name).to_lowercase()).collect();
        // An excluded project renamed in the hub keeps its files under the old name; that folder stays out too
        let excluded_ids: HashSet<&str> = full
            .projects
            .iter()
            .filter(|p| excluded.contains(&p.id))
            .flat_map(|p| &p.tracks)
            .flat_map(|t| t.versions.iter().map(|v| v.id.as_str()).chain(t.stems.iter().map(|s| s.id.as_str())))
            .collect();
        for e in entries.iter().filter(|e| excluded_ids.contains(e.remote_id.as_str())) {
            let dir = e.path.split('/').next().unwrap_or_default().to_lowercase();
            if !excluded_dirs.contains(&dir) {
                excluded_dirs.push(dir);
            }
        }
        let outside = |path: &str| excluded_dirs.iter().any(|d| path.split('/').next().is_some_and(|first| first.to_lowercase() == *d));
        // A project sharing its folder with an excluded one stays out as well, else it would write into that folder
        let (shadowed, projects): (Vec<_>, Vec<_>) =
            full.projects.into_iter().filter(|p| !excluded.contains(&p.id)).partition(|p| excluded_dirs.contains(&safe_name(&p.name).to_lowercase()));
        let remote = remote::State { projects };

        // A synced folder gone (a drive not mounted, a folder moved) would look like every file deleted here
        if !entries.is_empty() && !self.root.exists() {
            return Err(Error::Io(io::Error::new(io::ErrorKind::NotFound, format!("Der Ordner {} fehlt, ist das Laufwerk verbunden?", self.root.display()))));
        }
        fs::create_dir_all(&self.root)?;
        let kept: Vec<IndexEntry> = entries.iter().filter(|e| outside(&e.path)).cloned().collect();
        entries.retain(|e| !outside(&e.path));
        let disk: Vec<_> = scan::scan(&self.root, &entries, now, &mut self.hashed)?.into_iter().filter(|d| !outside(&d.path)).collect();

        let actions = plan(&remote, &entries, &disk, now);
        let files = actions.iter().filter(|a| is_transfer(a)).count();
        let mut run = Run {
            hub: &self.hub,
            root: &self.root,
            remote: &remote,
            entries,
            changes: Vec::new(),
            index_file: &self.index_file,
            account: &self.account,
            kept,
            journal: None,
            report: Report::default(),
            projects: HashMap::new(),
            tracks: HashMap::new(),
            progress: &progress,
            file: 0,
            files,
        };
        run.report.skipped.extend(shadowed.iter().map(|p| (safe_name(&p.name), SkipReason::Collision)));
        // On disk after every action: a crash mid-round must not leave an index that calls a renamed file deleted
        let mut result = Ok(());
        for action in actions {
            if stop() {
                break;
            }
            let path = action_path(&action).to_string();
            match run.apply(action) {
                Ok(()) => {}
                Err(e @ (Error::Unauthorized | Error::Network(_))) => {
                    result = Err(e);
                    break;
                }
                Err(e) => run.report.problems.push(Problem { path, message: e.to_string() }),
            }
            run.flush()?;
        }

        // Forget what is gone on both sides
        let ids: HashSet<&str> = remote.projects.iter().flat_map(|p| &p.tracks).flat_map(|t| t.versions.iter().map(|v| v.id.as_str()).chain(t.stems.iter().map(|s| s.id.as_str()))).collect();
        run.entries.retain(|e| ids.contains(e.remote_id.as_str()) || checked_path(&self.root, &e.path).is_ok_and(|p| p.exists()));
        run.entries.extend(run.kept);
        index::save(&self.index_file, &self.hub.origin(), &self.account, &self.root, run.entries)?;
        result.map(|()| run.report)
    }
}

fn is_transfer(action: &Action) -> bool {
    matches!(action, Action::Download { .. } | Action::UploadVersion { .. } | Action::UploadStem { .. } | Action::ReplaceStem { .. } | Action::KeepAside { .. })
}

fn action_path(action: &Action) -> &str {
    match action {
        Action::Recase(_) => "",
        Action::Download { path, .. }
        | Action::Remember { path, .. }
        | Action::UploadVersion { path, .. }
        | Action::UploadStem { path, .. }
        | Action::ReplaceStem { path, .. }
        | Action::TrashRemote { path, .. }
        | Action::TrashLocal { path }
        | Action::KeepAside { path, .. }
        | Action::Skip { path, .. } => path,
        Action::MoveLocal { from, .. } | Action::Relabel { from, .. } => from,
    }
}

struct Run<'a, H: Hub> {
    hub: &'a H,
    root: &'a Path,
    remote: &'a remote::State,
    entries: Vec<IndexEntry>,
    // What the current action changed in `entries`, for the journal
    changes: Vec<Change>,
    index_file: &'a Path,
    account: &'a str,
    kept: Vec<IndexEntry>,
    journal: Option<String>,
    report: Report,
    // Created during this round, by name
    projects: HashMap<String, String>,
    tracks: HashMap<(String, String), String>,
    progress: &'a dyn Fn(&Progress),
    // The transfer under way and how many the round has
    file: usize,
    files: usize,
}

fn checked_path(root: &Path, path: &str) -> Result<PathBuf> {
    if path.is_empty() || !Path::new(path).components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(Error::Io(io::Error::new(io::ErrorKind::InvalidInput, "Invalid sync path")));
    }
    Ok(root.join(path))
}

impl<H: Hub> Run<'_, H> {
    fn abs(&self, path: &str) -> Result<PathBuf> {
        checked_path(self.root, path)
    }

    fn remember(&mut self, path: &str, kind: Kind, remote_id: &str, sha256: Option<String>) -> Result<()> {
        let meta = fs::metadata(self.abs(path)?)?;
        self.change(Change::Put(IndexEntry {
            path: path.into(),
            kind,
            remote_id: remote_id.into(),
            size: meta.len(),
            modified: scan::modified_secs(&meta),
            sha256,
        }));
        Ok(())
    }

    fn forget(&mut self, path: &str) {
        self.change(Change::Forget(path.into()));
    }

    fn change(&mut self, change: Change) {
        change.apply(&mut self.entries);
        self.changes.push(change);
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.changes.is_empty() {
            // If an append fails mid-line, a retry must start a fresh journal.
            if let Some(journal) = self.journal.take() {
                index::append(self.index_file, &journal, &self.changes)?;
                self.journal = Some(journal);
            } else {
                let all = [self.entries.as_slice(), &self.kept].concat();
                self.journal = Some(index::begin(self.index_file, &self.hub.origin(), self.account, self.root, all)?);
            }
            self.changes.clear();
        }
        Ok(())
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        if from == to {
            return Ok(());
        }
        let source = self.abs(from)?;
        let target = self.abs(to)?;
        fs::create_dir_all(target.parent().unwrap())?;
        fs::rename(source, target)?;
        Ok(())
    }

    // Puts a local file out of the hub's way, never over another file
    fn move_aside(&mut self, from: &str, to: &str) -> Result<()> {
        if self.abs(to)?.exists() {
            return Err(Error::Io(io::Error::new(io::ErrorKind::AlreadyExists, format!("{to} ist schon da"))));
        }
        // A crash after the rename must never turn a pending download into a hub deletion.
        self.forget(from);
        self.flush()?;
        self.rename(from, to)
    }

    // Hash and size of a version or stem in the hub
    fn remote_file(&self, id: &str) -> Option<(Option<String>, u64)> {
        self.remote.projects.iter().flat_map(|p| &p.tracks).find_map(|t| {
            t.versions
                .iter()
                .find(|v| v.id == id)
                .map(|v| (v.sha256.clone(), v.file_size))
                .or_else(|| t.stems.iter().find(|s| s.id == id).map(|s| (s.sha256.clone(), s.file_size)))
        })
    }

    // Tells `progress` where the transfer of `path` stands
    fn progress_of(&self, path: &str, upload: bool, total: u64) -> impl Fn(u64) + '_ {
        let path = path.to_string();
        move |done| (self.progress)(&Progress { path: path.clone(), upload, done, total, file: self.file, files: self.files })
    }

    // Hashes a file and sends it with `send`; the transfer shows up before hashing a large file takes its time
    fn upload<T>(&self, path: &str, send: impl FnOnce(&H, &Path, &str, &dyn Fn(u64)) -> Result<T>) -> Result<(T, String)> {
        let file = self.abs(path)?;
        let progress = self.progress_of(path, true, fs::metadata(&file)?.len());
        progress(0);
        let sha = scan::sha256(&file)?;
        let sent = send(self.hub, &file, &sha, &progress)?;
        Ok((sent, sha))
    }

    fn track_of_stem(&self, stem_id: &str) -> Option<String> {
        self.remote.projects.iter().flat_map(|p| &p.tracks).find(|t| t.stems.iter().any(|s| s.id == stem_id)).map(|t| t.id.clone())
    }

    fn download(&mut self, path: &str, kind: Kind, remote_id: &str) -> Result<()> {
        let target = self.abs(path)?;
        fs::create_dir_all(target.parent().unwrap())?;
        let part = target.with_file_name(format!(".musichub-{}.part", file_of(path)));
        let (sha, size) = self.remote_file(remote_id).unwrap_or_default();
        let downloaded = {
            let progress = self.progress_of(path, false, size);
            progress(0);
            self.hub.download(kind, remote_id, &part, &progress)
        };
        if let Err(e) = downloaded {
            let _ = fs::remove_file(&part);
            return Err(e);
        }
        fs::rename(&part, &target)?;
        let sha = match sha {
            Some(sha) => sha,
            None => scan::sha256(&target)?,
        };
        self.remember(path, kind, remote_id, Some(sha))?;
        self.report.downloaded.push(path.into());
        Ok(())
    }

    fn project(&mut self, project: &ProjectRef) -> Result<String> {
        match project {
            ProjectRef::Existing(id) => Ok(id.clone()),
            ProjectRef::New(name) => {
                if let Some(id) = self.projects.get(name) {
                    return Ok(id.clone());
                }
                let id = self.hub.create_project(name)?;
                self.projects.insert(name.clone(), id.clone());
                Ok(id)
            }
        }
    }

    fn track(&mut self, track: &TrackRef) -> Result<String> {
        match track {
            TrackRef::Existing(id) => Ok(id.clone()),
            TrackRef::New { project, name } => {
                let project_id = self.project(project)?;
                let key = (project_id.clone(), name.clone());
                if let Some(id) = self.tracks.get(&key) {
                    return Ok(id.clone());
                }
                let id = self.hub.create_track(&project_id, name)?;
                self.tracks.insert(key, id.clone());
                Ok(id)
            }
        }
    }

    // Keep the local version folder's spelling. A mix in the project folder becomes its own track.
    fn version_dir(path: &str) -> String {
        let parts: Vec<&str> = path.split('/').collect();
        match parts.as_slice() {
            [project, file] => format!("{project}/{}/{VERSIONS}", safe_name(&stem_name(file))),
            [project, track, _] => format!("{project}/{track}/{VERSIONS}"),
            [_, _, _, _] => folder_of(path).into(),
            _ => String::new(),
        }
    }

    // Moves an uploaded file to `to`, where the hub's name puts it, and remembers it there
    fn place_upload(&mut self, path: &str, to: String, kind: Kind, remote_id: &str, sha: String) -> Result<()> {
        // Saved over an existing file: the old one comes down again in the next round
        let target = if self.abs(&to)?.exists() { path.to_string() } else { to };
        // It is in the hub now: a file that can't move yet (locked, say) is remembered where it is, the next round moves it
        let target = if self.rename(path, &target).is_ok() { target } else { path.to_string() };
        self.forget(path);
        self.remember(&target, kind, remote_id, Some(sha))?;
        self.report.uploaded.push(target);
        Ok(())
    }

    fn apply(&mut self, action: Action) -> Result<()> {
        if is_transfer(&action) {
            self.file += 1;
        }
        match action {
            Action::Recase(paths) => {
                self.change(Change::Recase(paths));
                Ok(())
            }
            Action::Download { path, kind, remote_id } => self.download(&path, kind, &remote_id),
            Action::Remember { path, kind, remote_id, sha256 } => self.remember(&path, kind, &remote_id, sha256),
            Action::MoveLocal { from, to } => {
                let entry = self.entries.iter().find(|e| e.path == from).cloned();
                self.rename(&from, &to)?;
                self.forget(&from);
                if let Some(e) = entry {
                    self.remember(&to, e.kind, &e.remote_id, e.sha256)?;
                }
                Ok(())
            }
            Action::UploadVersion { path, track, label, parent_version_id } => {
                let track_id = self.track(&track)?;
                let (version, sha) =
                    self.upload(&path, |hub, file, sha, progress| hub.upload_version(&track_id, file, label.as_deref(), parent_version_id.as_deref(), sha, progress))?;
                let to = format!("{}/{}", Self::version_dir(&path), version_file(&version));
                self.place_upload(&path, to, Kind::Version, &version.id, sha)
            }
            Action::UploadStem { path, track, name } => {
                let track_id = self.track(&track)?;
                let (stem, sha) = self.upload(&path, |hub, file, sha, progress| hub.upload_stem(&track_id, file, &name, sha, progress))?;
                let to = format!("{}/{}", folder_of(&path), stem_file(&stem));
                self.place_upload(&path, to, Kind::Stem, &stem.id, sha)
            }
            Action::ReplaceStem { path, stem_id } => {
                let track_id = self.track_of_stem(&stem_id).unwrap_or_default();
                match self.upload(&path, |hub, file, sha, progress| hub.replace_stem(&track_id, &stem_id, file, sha, progress)) {
                    Ok((_, sha)) => {
                        self.remember(&path, Kind::Stem, &stem_id, Some(sha))?;
                        self.report.uploaded.push(path);
                        Ok(())
                    }
                    // The track is open: its stems stay as everyone agreed to share them; the local file moves aside
                    Err(Error::Conflict(message)) => {
                        let aside = aside_path(&path, |p| self.abs(p).is_ok_and(|p| p.exists()));
                        self.move_aside(&path, &aside)?;
                        self.download(&path, Kind::Stem, &stem_id)?;
                        self.report.problems.push(Problem { path: aside, message });
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            }
            Action::Relabel { from, to, version_id, label } => {
                self.hub.relabel(&version_id, label.as_deref())?;
                let sha = self.entries.iter().find(|e| e.path == from).and_then(|e| e.sha256.clone());
                self.forget(&from);
                self.remember(&to, Kind::Version, &version_id, sha)
            }
            Action::TrashRemote { path, kind, remote_id } => match self.hub.trash(kind, &remote_id) {
                Ok(()) => {
                    self.forget(&path);
                    Ok(())
                }
                // Only owners delete versions: the file comes back in the next round
                Err(Error::Forbidden) => {
                    self.forget(&path);
                    self.report.problems.push(Problem { path, message: "Löschen darf nur, wem das Projekt gehört, die Datei kommt zurück".into() });
                    Ok(())
                }
                Err(e) => Err(e),
            },
            Action::TrashLocal { path } => {
                trash::delete(self.abs(&path)?).map_err(|e| Error::Io(std::io::Error::other(e.to_string())))?;
                self.forget(&path);
                Ok(())
            }
            Action::KeepAside { path, to, kind, remote_id } => {
                self.move_aside(&path, &to)?;
                self.download(&path, kind, &remote_id)?;
                self.report.problems.push(Problem { path: to, message: "Deine Fassung liegt daneben, die Datei aus dem Hub ist aktuell".into() });
                Ok(())
            }
            Action::Skip { path, reason } => {
                if reason == SkipReason::Busy {
                    self.report.busy += 1;
                } else {
                    self.report.skipped.push((path, reason));
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_paths_reject_traversal_and_absolute_paths() {
        let root = Path::new("sync");
        for path in ["", ".", "..", "../outside.wav", "Project/../outside.wav", "/outside.wav"] {
            assert!(matches!(checked_path(root, path), Err(Error::Io(e)) if e.kind() == io::ErrorKind::InvalidInput), "{path:?}");
        }
        #[cfg(windows)]
        for path in [r"C:\outside.wav", r"C:outside.wav", r"\\server\share\outside.wav", r"Project\..\outside.wav"] {
            assert!(checked_path(root, path).is_err(), "{path:?}");
        }
        assert_eq!(checked_path(root, "Project/Track/Stems/Drums.wav").unwrap(), root.join("Project/Track/Stems/Drums.wav"));
    }
}
