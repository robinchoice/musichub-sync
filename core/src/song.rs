use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::layout::{aside_path, file_of, folder_of, is_aside, is_audio, is_noise, stem_file, stem_name, version_file, STEMS, VERSIONS};
use crate::plan::{Action, DiskFile, IndexEntry, Kind, SkipReason, TrackRef, SETTLE_SECS};
use crate::remote::{Project, State, Track};
use crate::{index, scan};

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Choice {
    pub track_id: String,
    pub path: String,
    pub hash: String,
    pub kind: Option<Kind>,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Song {
    #[serde(default)]
    pub choices: Vec<Choice>,
    #[serde(default)]
    pub since: Option<u64>,
    pub folder: PathBuf,
    pub project_id: String,
    pub track_id: String,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

impl Song {
    pub fn track<'a>(&self, state: &'a State) -> io::Result<(&'a Project, &'a Track)> {
        state
            .projects
            .iter()
            .find(|p| p.id == self.project_id)
            .and_then(|p| p.tracks.iter().find(|t| t.id == self.track_id).map(|t| (p, t)))
            .ok_or_else(|| invalid("Track nicht mehr im Projekt / Track missing from project"))
    }

    pub fn index(&self, dir: &Path, hub: &str, user: &str) -> io::Result<(PathBuf, Vec<IndexEntry>)> {
        let root = &self.folder;
        let file = index::file_for(&dir.join("songs"), &self.track_id, root);
        let owner = index::file_for(&dir.join("songs"), "", root);
        if owner.try_exists()? {
            if !index::is_for(&owner, hub, root) {
                return Err(invalid("Anderer Hub / Different hub"));
            }
            index::load(&owner, hub, user, root)?;
        }
        if file.try_exists()? && !index::is_for(&file, hub, root) {
            return Err(invalid("Ordner bereits belegt / Folder already in use"));
        }
        if !owner.try_exists()? {
            for parent in root.ancestors() {
                index::load(&index::file_for(dir, hub, parent), hub, user, parent)?;
                index::load(&dir.join("index.json"), hub, user, parent)?;
            }
        }
        Ok((file.clone(), index::load(&file, hub, user, root)?))
    }

    pub fn validate(&self, others: &[Song], mirror: Option<&Path>) -> io::Result<()> {
        if !self.folder.is_absolute()
            || !self.folder.is_dir()
            || self.folder.canonicalize()? != self.folder
            || self.folder.ancestors().any(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("logicx")))
        {
            return Err(invalid("Songordner fehlt oder ist ungültig / Missing or invalid song folder"));
        }
        let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
        let a = lower(&self.folder);
        let canon = |p: &Path| lower(&p.canonicalize().unwrap_or_else(|_| p.into()));
        let overlaps = |p: &Path| {
            let b = canon(p);
            a.starts_with(&b) || b.starts_with(&a)
        };
        if mirror.is_some_and(|p| lower(p).starts_with(&a) || canon(p).starts_with(&a))
            || others.iter().any(|s| s.track_id == self.track_id || overlaps(&s.folder))
        {
            return Err(invalid("Track oder Ordner bereits belegt / Track or folder already in use"));
        }
        Ok(())
    }

    pub fn prepare(&self, dir: &Path, hub: &str, user: &str) -> io::Result<()> {
        self.index(dir, hub, user)?;
        let owner = index::file_for(&dir.join("songs"), "", &self.folder);
        index::save(&owner, hub, user, &self.folder, vec![])?;
        for dir in [STEMS, VERSIONS] {
            let path = self.folder.join(dir);
            if !path.try_exists()? {
                fs::create_dir(&path)?;
            }
            check_dir(&path)?;
        }
        Ok(())
    }

    pub fn present(&self) -> io::Result<()> {
        for dir in [STEMS, VERSIONS] {
            check_dir(&self.folder.join(dir))?;
        }
        Ok(())
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    pub preview_id: String,
    project: String,
    track: String,
    can_upload: bool,
    matches: Vec<serde_json::Value>,
    pub downloads: Vec<serde_json::Value>,
    download_bytes: u64,
    local_only: Vec<String>,
    pub pending: Vec<Choice>,
    stops_mirror: bool,
    linked: bool,
}

impl Song {
    pub fn preview(
        &self, hub: &impl crate::hub::Hub, state: &State, dir: &Path, user: &str,
        now: u64, linked: bool, stops_mirror: bool,
    ) -> crate::hub::Result<Preview> {
        use serde_json::json;
        use sha2::{Digest, Sha256};

        let (project, track) = self.track(state)?;
        let mut track = track.clone();
        let (_, entries) = self.index(dir, &hub.origin(), user)?;
        let mut problems = vec![];
        let mut disk = scan(&self.folder, now, !linked, &mut Default::default(), &mut Default::default(), &mut problems)?;
        if let Some(problem) = problems.first() {
            return Err(invalid(&format!("{}: {}", problem.path, problem.message)).into());
        }
        disk.sort_by(|a, b| a.path.cmp(&b.path));
        if let Some(d) = disk.iter().find(|d| d.sha256.is_none()) {
            return Err(invalid(&format!("Datei noch in Arbeit / File busy: {}", d.path)).into());
        }
        crate::run::verify_song(hub, &mut track, &entries, &disk, &|| false, &|_| {})?;
        let mut pending = vec![];
        let actions = plan(self, &track, project.can_upload, &entries, &disk, &mut pending);
        let mut matches = vec![];
        let mut downloads = vec![];
        let mut download_bytes = 0;
        let mut local_only = vec![];
        let mut remaining: HashSet<_> = disk.iter().map(|d| d.path.as_str()).collect();
        for action in actions {
            match action {
                Action::Remember { path, kind, remote_id, .. } => {
                    remaining.remove(path.as_str());
                    matches.push(json!({"path":path, "kind":kind, "remoteId":remote_id}));
                }
                Action::Download { ref path, kind, ref remote_id } | Action::KeepAside { ref path, kind, ref remote_id, .. } => {
                    let bytes = match kind {
                        Kind::Stem => track.stems.iter().find(|s| s.id == *remote_id).map(|s| s.file_size),
                        Kind::Version => track.versions.iter().find(|v| v.id == *remote_id).map(|v| v.file_size),
                    }.unwrap();
                    download_bytes += bytes;
                    let replaces = remaining.remove(path.as_str());
                    let mut file = json!({"path":path, "kind":kind, "remoteId":remote_id, "bytes":bytes});
                    if let Action::KeepAside { to, .. } = action {
                        file["keepLocalAs"] = json!(to);
                    } else if replaces {
                        file["replaceLocal"] = json!(true);
                    }
                    downloads.push(file);
                }
                Action::Skip { path, reason: SkipReason::LocalOnly | SkipReason::NoUploadRights } => {
                    remaining.remove(path.as_str());
                    local_only.push(path);
                }
                Action::Skip { path, .. } => return Err(invalid(&format!("Konflikt / Conflict: {path}")).into()),
                _ => return Err(invalid("Unsicherer Abgleich / Unsafe sync").into()),
            }
        }
        for c in &pending { remaining.remove(c.path.as_str()); }
        for d in disk.iter().filter(|d| remaining.contains(d.path.as_str())) {
            if let Some(e) = entries.iter().find(|e| e.path == d.path && e.sha256 == d.sha256 && track.file_ids().any(|id| id == e.remote_id)) {
                matches.push(json!({"path":d.path, "kind":e.kind, "remoteId":e.remote_id}));
            } else {
                local_only.push(d.path.clone());
            }
        }
        let mut preview = Preview {
            preview_id: String::new(), project: project.name.clone(), track: track.name.clone(), can_upload: project.can_upload,
            matches, downloads, download_bytes, local_only, pending, stops_mirror, linked,
        };
        let local: Vec<_> = disk.iter().map(|d| (&d.path, &d.sha256)).collect();
        let basis = (hub.origin(), user, self, track, entries, local, &preview);
        preview.preview_id = format!("{:x}", Sha256::digest(serde_json::to_vec(&basis).map_err(io::Error::from)?));
        Ok(preview)
    }
}

fn check_dir(dir: &Path) -> io::Result<()> {
    if !dir.symlink_metadata()?.is_dir() {
        return Err(invalid("Kein regulärer Ordner / Not a regular directory"));
    }
    Ok(())
}

pub(crate) fn checked(root: &Path, path: &str) -> io::Result<PathBuf> {
    let dir = folder_of(path);
    if !matches!(dir, "" | STEMS | VERSIONS) || !is_audio(file_of(path)) || file_of(path).contains(['\\', ':']) {
        return Err(invalid("Invalid song path"));
    }
    check_dir(root)?;
    check_dir(&root.join(dir))?;
    let target = root.join(path);
    match target.symlink_metadata() {
        Ok(m) if m.is_file() => Ok(target),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(target),
        _ => Err(invalid("Invalid song file")),
    }
}

pub(crate) fn scan(
    root: &Path,
    now: u64,
    allow_missing: bool,
    cache: &mut scan::Hashed,
    next: &mut scan::Hashed,
    problems: &mut Vec<crate::run::Problem>,
) -> io::Result<Vec<DiskFile>> {
    let mut files = vec![];
    for dir in ["", STEMS, VERSIONS] {
        match check_dir(&root.join(dir)) {
            Err(e) if allow_missing && !dir.is_empty() && e.kind() == io::ErrorKind::NotFound => continue,
            result => result?,
        }
        for entry in fs::read_dir(root.join(dir))? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                problems.push(crate::run::Problem { path: entry.path().display().to_string(), message: "Invalid UTF-8".into() });
                continue;
            };
            if !is_audio(&name) || is_noise(&name) {
                continue;
            }
            let path = if dir.is_empty() { name } else { format!("{dir}/{name}") };
            let file = match checked(root, &path) {
                Ok(file) => file,
                Err(e) => {
                    problems.push(crate::run::Problem { path: entry.path().display().to_string(), message: e.to_string() });
                    continue;
                }
            };
            let meta = file.metadata()?;
            let modified = scan::modified_secs(&meta);
            if now.saturating_sub(modified) < SETTLE_SECS {
                files.push(DiskFile { path, size: meta.len(), modified, sha256: None });
                continue;
            }
            let stamp = meta.modified()?.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() as u64;
            let key = (file.to_string_lossy().into_owned(), meta.len(), stamp);
            let hash = match cache.remove(&key) {
                Some(hash) => hash,
                None => scan::sha256(&file)?,
            };
            next.insert(key, hash.clone());
            files.push(DiskFile { path, size: meta.len(), modified, sha256: Some(hash) });
        }
    }
    Ok(files)
}

// A Logic take suffix identifies an export of the same region, not another instrument.
fn region(name: &str) -> Option<(&str, u32)> {
    let (prefix, tail) = name.rsplit_once('#')?;
    let (_, channel) = prefix.rsplit_once('_')?;
    channel.parse::<u32>().ok()?;
    let (part, take) = tail.split_once('_').unwrap_or((tail, "0"));
    if part.len() < 2 || !part.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((&name[..prefix.len() + part.len() + 1], take.parse().ok()?))
}

fn same_region(path: &str, canonical: &str) -> bool {
    let name = stem_name(file_of(path));
    let target = stem_name(file_of(canonical));
    match (region(&name), region(&target)) {
        (Some((a, _)), Some((b, _))) => a.eq_ignore_ascii_case(b),
        (None, None) => true,
        _ => false,
    }
}

fn suggestion(path: &str) -> Option<Kind> {
    let name = stem_name(file_of(path));
    match folder_of(path) {
        STEMS => Some(Kind::Stem),
        VERSIONS => Some(Kind::Version),
        _ if region(&name).is_some() => Some(Kind::Stem),
        _ if crate::layout::parse_version_file(path).is_some()
            || name.to_lowercase().split(|c: char| !c.is_alphabetic()).any(|s| matches!(s, "mix" | "mixdown" | "bounce" | "master")) =>
        {
            Some(Kind::Version)
        }
        _ => None,
    }
}

pub(crate) fn plan(
    song: &Song,
    track: &Track,
    writable: bool,
    entries: &[IndexEntry],
    disk: &[DiskFile],
    pending: &mut Vec<Choice>,
) -> Vec<Action> {
    let mut actions = vec![];
    let mut remaining = std::collections::BTreeMap::new();
    for d in disk {
        if remaining.insert(d.path.to_lowercase(), d).is_some() {
            return vec![Action::Skip { path: d.path.clone(), reason: SkipReason::Collision }];
        }
    }
    let mut direct = vec![];
    let mut suppressed = HashSet::new();
    for d in disk.iter().filter(|d| !d.path.contains('/') && !is_aside(&d.path)) {
        let name = stem_name(&d.path);
        let Some((key, take)) = region(&name) else { continue };
        if disk.iter().any(|other| !other.path.contains('/') && region(&stem_name(&other.path)).is_some_and(|(k, t)| k == key && t > take))
        {
            suppressed.insert(d.path.clone());
        }
    }
    let versions = track.versions.iter().map(|v| (Kind::Version, &v.id, format!("{VERSIONS}/{}", version_file(v)), v.file_size, &v.sha256));
    let stems = track.stems.iter().map(|s| (Kind::Stem, &s.id, format!("{STEMS}/{}", stem_file(s)), s.file_size, &s.sha256));
    let remote: Vec<_> = versions.chain(stems).collect();
    let mut reserved = HashSet::new();
    for (_, _, path, _, _) in &remote {
        if !reserved.insert(path.to_lowercase()) || is_aside(file_of(path)) {
            return vec![Action::Skip { path: path.clone(), reason: SkipReason::Collision }];
        }
    }
    let skip = |path: &str, reason| Action::Skip { path: path.into(), reason };
    for &(kind, id, ref canonical, size, hash) in &remote {
        let old = entries.iter().rev().find(|e| e.kind == kind && e.remote_id == *id);
        let dir = folder_of(canonical);
        let available = |path: &str| {
            (folder_of(path) == dir || !path.contains('/')) && !reserved.contains(&path.to_lowercase()) && !is_aside(file_of(path))
        };
        let local = remaining
            .remove(&canonical.to_lowercase())
            .or_else(|| old.filter(|e| available(&e.path)).and_then(|e| remaining.remove(&e.path.to_lowercase())))
            .or_else(|| {
                let mut matches = remaining
                    .iter()
                    .filter(|(_, d)| {
                        available(&d.path)
                            && (d.path.contains('/') || suggestion(&d.path) == Some(kind) && !suppressed.contains(&d.path))
                            && (kind != Kind::Stem || same_region(&d.path, canonical))
                            && d.size == size
                            && hash.is_some()
                            && d.sha256 == *hash
                            && !entries.iter().any(|e| e.path == d.path)
                    })
                    .map(|(key, _)| key.clone());
                let key = matches.next()?;
                if matches.next().is_some() || remote.iter().filter(|(_, _, p, _, h)| folder_of(p) == dir && *h == hash).count() > 1 {
                    return None;
                }
                remaining.remove(&key)
            });
        let Some(d) = local else {
            actions.push(Action::Download { path: canonical.clone(), kind, remote_id: id.clone() });
            continue;
        };
        direct.push((id, d, hash));
        let path = d.path.clone();
        let base = old.filter(|e| e.path == path);
        actions.push(if d.sha256.is_none() {
            skip(&path, SkipReason::Busy)
        } else if d.size == size && d.sha256 == *hash {
            if base.is_some_and(|e| e.sha256 == *hash && e.unchanged(d)) {
                continue;
            }
            Action::Remember { path, kind, remote_id: id.clone(), sha256: hash.clone() }
        } else if base.is_some_and(|e| e.sha256 == d.sha256) {
            Action::Download { path, kind, remote_id: id.clone() }
        } else if !base.is_some_and(|e| hash.is_some() && e.sha256 == *hash) {
            let to = aside_path(&path, |p| reserved.contains(&p.to_lowercase()) || disk.iter().any(|d| d.path.eq_ignore_ascii_case(p)));
            Action::KeepAside { path, to, kind, remote_id: id.clone() }
        } else if !writable {
            skip(&path, SkipReason::NoUploadRights)
        } else if kind == Kind::Stem {
            Action::ReplaceStem { path, track_id: track.id.clone(), stem_id: id.clone() }
        } else {
            Action::UploadVersion { path, track: TrackRef::Existing(track.id.clone()), label: None, parent_version_id: Some(id.clone()) }
        });
    }
    for d in remaining.values() {
        let path = d.path.clone();
        let name = file_of(&path);
        if is_aside(name) {
            actions.push(skip(&path, SkipReason::LocalOnly));
            continue;
        }
        let Some(hash) = &d.sha256 else {
            actions.push(skip(&path, SkipReason::Busy));
            continue;
        };
        let previous = entries.iter().find(|e| e.path == path);
        if previous.is_some_and(|e| e.sha256 == d.sha256) {
            continue;
        }
        let decision = song.choices.iter().find(|c| c.path == path && &c.hash == hash && c.track_id == track.id);
        if decision.is_some_and(|c| c.kind.is_none()) {
            continue;
        }
        if remote.iter().any(|(kind, _, p, size, h)| {
            (folder_of(p) == folder_of(&path) || !path.contains('/') && suggestion(&path) == Some(*kind))
                && (*kind != Kind::Stem || same_region(&path, p))
                && d.size == *size
                && d.sha256 == **h
        }) {
            actions.push(skip(&path, SkipReason::LocalOnly));
            continue;
        }
        if !writable {
            actions.push(skip(&path, SkipReason::NoUploadRights));
            continue;
        }
        let older = suppressed.contains(&path);
        let mut kind = if older { None } else { suggestion(&path) };
        if let Some(choice) = decision {
            kind = choice.kind;
        } else if !path.contains('/')
            || song.since.is_none_or(|since| d.modified <= since)
            || previous.is_some()
            || song.choices.iter().any(|c| c.path == path)
        {
            pending.push(Choice { track_id: track.id.clone(), path, hash: hash.clone(), kind });
            continue;
        }
        let Some(kind) = kind else {
            continue;
        };
        let track_ref = TrackRef::Existing(track.id.clone());
        if kind == Kind::Version {
            actions.push(Action::UploadVersion { label: Some(stem_name(name)), path, track: track_ref, parent_version_id: None });
            continue;
        }
        if older {
            actions.push(skip(&path, SkipReason::Collision));
            continue;
        }
        let stem = stem_name(name);
        let stable = if !path.contains('/') { region(&stem).map_or(stem.as_str(), |(key, _)| key) } else { &stem };
        let mut matches =
            track.stems.iter().filter(|s| region(&s.name).map_or(s.name.as_str(), |(key, _)| key).eq_ignore_ascii_case(stable));
        if let Some(s) = matches.next() {
            if matches.next().is_some()
                || !direct.iter().any(|(id, file, h)| {
                    **id == s.id
                        && file.sha256 == **h
                        && entries.iter().any(|e| e.path == file.path && e.remote_id == s.id && e.sha256 == **h)
                })
            {
                actions.push(skip(&path, SkipReason::Collision));
            } else {
                actions.push(Action::ReplaceStem { path, track_id: track.id.clone(), stem_id: s.id.clone() });
            }
        } else {
            actions.push(Action::UploadStem { name: stable.to_owned(), path, dir: None, track: track_ref });
        }
    }
    actions.retain(|a| {
        let (path, kind) = match a {
            Action::UploadStem { path, .. } | Action::ReplaceStem { path, .. } => (path, Kind::Stem),
            Action::UploadVersion { path, .. } => (path, Kind::Version),
            _ => return true,
        };
        let Some(hash) = disk.iter().find(|f| f.path == *path).and_then(|f| f.sha256.as_ref()) else { return false };
        if let Some(c) = song.choices.iter().find(|c| c.path == *path && c.hash == *hash) {
            return c.kind == Some(kind);
        }
        if song.since.is_some() && !song.choices.iter().any(|c| c.path == *path && c.kind.is_none()) {
            return true;
        }
        pending.push(Choice { track_id: track.id.clone(), path: path.clone(), hash: hash.clone(), kind: Some(kind) });
        false
    });
    actions
}
