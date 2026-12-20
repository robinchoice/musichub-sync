// Whole sync rounds against an in-memory hub and a temporary folder

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Once;
use std::time::{SystemTime, UNIX_EPOCH};

use musichub_sync_core::hub::{Error, Hub, Result};
use musichub_sync_core::index;
use musichub_sync_core::plan::{Kind, SkipReason};
use musichub_sync_core::remote::{Project, State, Stem, Track, Version};
use musichub_sync_core::run::Syncer;
use musichub_sync_core::scan::sha256;

#[derive(Default)]
struct FakeHub {
    state: RefCell<State>,
    files: RefCell<HashMap<String, Vec<u8>>>,
    next: RefCell<u32>,
    // Stems of open tracks can't get a new file
    open_tracks: Vec<String>,
    // Versions only the owner may delete
    owner: bool,
    origin: String,
    // The process dies in the n-th upload, like a crash mid-round
    crash_at_upload: Option<u32>,
    uploads: RefCell<u32>,
    // This many downloads fail with a network error first
    downloads_failing: RefCell<u32>,
}

fn sha(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

impl FakeHub {
    fn new() -> Self {
        let hub = FakeHub { owner: true, ..Default::default() };
        hub.state.borrow_mut().projects.push(Project { id: "p1".into(), name: "Tiefgang".into(), can_upload: true, tracks: vec![] });
        let t = hub.add_track("p1", "Nachtbus");
        hub.add_version(&t, b"mix one", Some("Rough Mix"), None);
        hub.add_stem(&t, "Drums", b"drums");
        hub
    }

    fn id(&self, prefix: &str) -> String {
        *self.next.borrow_mut() += 1;
        format!("{prefix}{}", self.next.borrow())
    }

    fn track_mut<T>(&self, track_id: &str, f: impl FnOnce(&mut Track) -> T) -> T {
        let mut state = self.state.borrow_mut();
        let track = state.projects.iter_mut().flat_map(|p| &mut p.tracks).find(|t| t.id == track_id).expect("track");
        f(track)
    }

    fn add_track(&self, project_id: &str, name: &str) -> String {
        let id = self.id("t");
        let mut state = self.state.borrow_mut();
        let project = state.projects.iter_mut().find(|p| p.id == project_id).expect("project");
        project.tracks.push(Track { id: id.clone(), name: name.into(), versions: vec![], stems: vec![] });
        id
    }

    fn add_version(&self, track_id: &str, bytes: &[u8], label: Option<&str>, file_name: Option<&str>) -> Version {
        let id = self.id("v");
        self.files.borrow_mut().insert(id.clone(), bytes.to_vec());
        self.track_mut(track_id, |t| {
            let version = Version {
                id: id.clone(),
                version_number: t.versions.iter().map(|v| v.version_number).max().unwrap_or(0) + 1,
                label: label.map(Into::into),
                original_file_name: file_name.unwrap_or("bounce.wav").into(),
                file_size: bytes.len() as u64,
                sha256: Some(sha(bytes)),
            };
            t.versions.push(version.clone());
            version
        })
    }

    fn add_stem(&self, track_id: &str, name: &str, bytes: &[u8]) -> Stem {
        let id = self.id("s");
        self.files.borrow_mut().insert(id.clone(), bytes.to_vec());
        let stem = Stem { id, name: name.into(), original_file_name: format!("{name}.wav"), file_size: bytes.len() as u64, sha256: Some(sha(bytes)) };
        self.track_mut(track_id, |t| t.stems.push(stem.clone()));
        stem
    }

    fn versions(&self) -> Vec<Version> {
        self.state.borrow().projects.iter().flat_map(|p| &p.tracks).flat_map(|t| t.versions.clone()).collect()
    }
}

impl Hub for FakeHub {
    fn origin(&self) -> String {
        self.origin.clone()
    }

    fn state(&self) -> Result<Option<State>> {
        Ok(Some(self.state.borrow().clone()))
    }

    fn download(&self, _kind: Kind, id: &str, to: &Path, progress: &dyn Fn(u64)) -> Result<()> {
        if *self.downloads_failing.borrow() > 0 {
            *self.downloads_failing.borrow_mut() -= 1;
            return Err(Error::Network("weg".into()));
        }
        let bytes = &self.files.borrow()[id];
        fs::write(to, bytes)?;
        progress(bytes.len() as u64);
        Ok(())
    }

    fn create_project(&self, name: &str) -> Result<String> {
        let id = self.id("p");
        self.state.borrow_mut().projects.push(Project { id: id.clone(), name: name.into(), can_upload: true, tracks: vec![] });
        Ok(id)
    }

    fn create_track(&self, project_id: &str, name: &str) -> Result<String> {
        Ok(self.add_track(project_id, name))
    }

    fn upload_version(&self, track_id: &str, file: &Path, label: Option<&str>, _parent: Option<&str>, _sha: &str, progress: &dyn Fn(u64)) -> Result<Version> {
        *self.uploads.borrow_mut() += 1;
        if Some(*self.uploads.borrow()) == self.crash_at_upload {
            panic!("crash");
        }
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        let bytes = fs::read(file)?;
        progress(bytes.len() as u64);
        Ok(self.add_version(track_id, &bytes, label, Some(&name)))
    }

    fn upload_stem(&self, track_id: &str, file: &Path, name: &str, _sha: &str, progress: &dyn Fn(u64)) -> Result<Stem> {
        let bytes = fs::read(file)?;
        progress(bytes.len() as u64);
        Ok(self.add_stem(track_id, name, &bytes))
    }

    fn replace_stem(&self, track_id: &str, stem_id: &str, file: &Path, _sha: &str, progress: &dyn Fn(u64)) -> Result<Stem> {
        if self.open_tracks.iter().any(|t| t == track_id) {
            return Err(Error::Conflict("Der Track ist offen".into()));
        }
        let bytes = fs::read(file)?;
        progress(bytes.len() as u64);
        self.files.borrow_mut().insert(stem_id.into(), bytes.clone());
        Ok(self.track_mut(track_id, |t| {
            let stem = t.stems.iter_mut().find(|s| s.id == stem_id).unwrap();
            stem.file_size = bytes.len() as u64;
            stem.sha256 = Some(sha(&bytes));
            stem.clone()
        }))
    }

    fn relabel(&self, version_id: &str, label: Option<&str>) -> Result<()> {
        let mut state = self.state.borrow_mut();
        let version = state.projects.iter_mut().flat_map(|p| &mut p.tracks).flat_map(|t| &mut t.versions).find(|v| v.id == version_id).unwrap();
        version.label = label.map(Into::into);
        Ok(())
    }

    fn trash(&self, kind: Kind, id: &str) -> Result<()> {
        if kind == Kind::Version && !self.owner {
            return Err(Error::Forbidden);
        }
        for track in self.state.borrow_mut().projects.iter_mut().flat_map(|p| &mut p.tracks) {
            track.versions.retain(|v| v.id != id);
            track.stems.retain(|s| s.id != id);
        }
        Ok(())
    }
}

const V1: &str = "Tiefgang/Nachtbus/Versionen/v1 Rough Mix.wav";
const DRUMS: &str = "Tiefgang/Nachtbus/Stems/Drums.wav";

// Files written now count as settled
fn later() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() + 60
}

// The system trash of this test binary lives in a temporary folder, not in the user's
fn private_trash() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let dir = tempfile::tempdir().unwrap().keep();
        std::env::set_var("XDG_DATA_HOME", dir);
    });
}

struct Setup {
    _dir: tempfile::TempDir,
    root: std::path::PathBuf,
    syncer: Syncer<FakeHub>,
}

fn setup(hub: FakeHub) -> Setup {
    private_trash();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("Music Hub");
    let syncer = Syncer::new(hub, &root, dir.path(), "a@band.de");
    Setup { _dir: dir, root, syncer }
}

impl Setup {
    fn round(&mut self) -> musichub_sync_core::run::Report {
        self.syncer.run(&[], later(), || false, |_| {}).expect("round")
    }
    fn read(&self, path: &str) -> Vec<u8> {
        fs::read(self.root.join(path)).unwrap()
    }
    fn write(&self, path: &str, bytes: &[u8]) {
        fs::create_dir_all(self.root.join(path).parent().unwrap()).unwrap();
        fs::write(self.root.join(path), bytes).unwrap();
    }
    fn exists(&self, path: &str) -> bool {
        self.root.join(path).exists()
    }
    // A clean round afterwards: nothing left to do
    fn settled(&mut self) {
        let report = self.round();
        assert!(report.uploaded.is_empty() && report.downloaded.is_empty() && report.problems.is_empty(), "{report:?}");
    }
}

#[test]
fn the_first_round_brings_everything_down_the_second_has_nothing_to_do() {
    let mut s = setup(FakeHub::new());
    let report = s.round();
    assert_eq!(report.downloaded.len(), 2);
    assert_eq!(s.read(V1), b"mix one");
    assert_eq!(s.read(DRUMS), b"drums");
    s.settled();
}

#[test]
fn remote_dot_names_cannot_overwrite_files_outside_the_sync_folder() {
    let hub = FakeHub::new();
    {
        let mut state = hub.state.borrow_mut();
        state.projects[0].name = ".. ..".into();
        state.projects[0].tracks[0].name = "Samples".into();
    }
    let mut s = setup(hub);
    s.write("../Samples/Stems/Drums.wav", b"keep me");
    let report = s.round();
    assert!(report.problems.is_empty(), "{report:?}");
    assert_eq!(report.downloaded.len(), 2);
    assert_eq!(s.read("../Samples/Stems/Drums.wav"), b"keep me");
    assert_eq!(s.read("Ohne Namen/Samples/Stems/Drums.wav"), b"drums");
    assert_eq!(s.read("Ohne Namen/Samples/Versionen/v1 Rough Mix.wav"), b"mix one");
    s.settled();
}

#[test]
fn remote_extensions_cannot_write_outside_the_audio_subfolders() {
    let hub = FakeHub::new();
    hub.track_mut("t1", |t| {
        t.versions[0].original_file_name = "x./y".into();
        t.stems[0].name = ". .".into();
        t.stems[0].original_file_name = "x./y".into();
    });
    let mut s = setup(hub);
    s.write("Tiefgang/Nachtbus/y", b"keep me");
    let report = s.round();
    assert!(report.problems.is_empty(), "{report:?}");
    assert_eq!(report.downloaded.len(), 2);
    assert_eq!(s.read("Tiefgang/Nachtbus/y"), b"keep me");
    assert_eq!(s.read(V1), b"mix one");
    assert_eq!(s.read("Tiefgang/Nachtbus/Stems/Ohne Namen.wav"), b"drums");
    s.settled();
}

#[test]
fn a_bounce_goes_up_and_takes_the_versions_name() {
    let mut s = setup(FakeHub::new());
    s.round();
    s.write("Tiefgang/Nachtbus/Versionen/Nachtbus Final.wav", b"mix two");
    let report = s.round();
    assert_eq!(report.uploaded, vec!["Tiefgang/Nachtbus/Versionen/v2 Nachtbus Final.wav"]);
    assert!(!s.exists("Tiefgang/Nachtbus/Versionen/Nachtbus Final.wav"));
    assert_eq!(s.syncer.hub.versions().last().unwrap().label.as_deref(), Some("Nachtbus Final"));
    s.settled();
}

#[test]
fn regression_a_file_written_again_after_the_scan_is_not_remembered_as_synced() {
    let mut s = setup(FakeHub::new());
    s.write(V1, b"mix one");
    s.write(DRUMS, b"drums");
    let drums = s.root.join(DRUMS);
    let rewritten = std::cell::Cell::new(false);
    // The first ask comes after the scan and before any action
    let stop = || {
        if !rewritten.replace(true) {
            fs::write(&drums, b"drums, louder").unwrap();
        }
        false
    };
    let report = s.syncer.run(&[], later(), stop, |_| {}).expect("round");
    assert_eq!(report.busy, 1, "{report:?}");
}

#[cfg(unix)]
#[test]
fn regression_a_bounce_that_cannot_take_its_versions_name_goes_up_only_once() {
    use std::os::unix::fs::PermissionsExt;
    let mut s = setup(FakeHub::new());
    s.round();
    let bounce = "Tiefgang/Nachtbus/Versionen/Nachtbus Final.wav";
    s.write(bounce, b"mix two");
    let dir = s.root.join("Tiefgang/Nachtbus/Versionen");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
    // Root writes into read-only folders, so the move can't be made to fail there
    if fs::write(dir.join("probe"), b"").is_ok() {
        return;
    }
    s.round();
    s.round();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(s.syncer.hub.versions().len(), 2);
    s.round();
    assert!(s.exists("Tiefgang/Nachtbus/Versionen/v2 Nachtbus Final.wav") && !s.exists(bounce));
    s.settled();
}

#[test]
fn saving_over_a_version_adds_one_and_the_old_one_comes_back() {
    let mut s = setup(FakeHub::new());
    s.round();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    s.write(V1, b"mix one, louder");
    s.round();
    assert_eq!(s.read("Tiefgang/Nachtbus/Versionen/v2 Rough Mix.wav"), b"mix one, louder");
    s.round();
    assert_eq!(s.read(V1), b"mix one");
    s.settled();
}

#[test]
fn a_stem_changed_here_and_in_the_hub_comes_down_and_the_local_one_lies_next_to_it() {
    let mut s = setup(FakeHub::new());
    s.round();
    s.syncer.hub.replace_stem("t1", "s3", &{ let f = s._dir.path().join("hub.wav"); fs::write(&f, b"drums, hub cut").unwrap(); f }, "x", &|_| {}).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    s.write(DRUMS, b"drums, my cut");
    let report = s.round();
    assert_eq!(s.read(DRUMS), b"drums, hub cut");
    assert_eq!(s.read("Tiefgang/Nachtbus/Stems/Drums (lokal).wav"), b"drums, my cut");
    assert_eq!(report.problems[0].path, "Tiefgang/Nachtbus/Stems/Drums (lokal).wav");
    assert!(report.skipped.is_empty());
    let report = s.round();
    assert_eq!(report.skipped, vec![("Tiefgang/Nachtbus/Stems/Drums (lokal).wav".to_string(), SkipReason::LocalOnly)]);
    assert!(report.uploaded.is_empty() && report.problems.is_empty(), "{report:?}");
}

#[test]
fn a_failed_download_after_moving_aside_fetches_again_instead_of_trashing() {
    let mut s = setup(FakeHub::new());
    s.round();
    s.syncer.hub.replace_stem("t1", "s3", &{ let f = s._dir.path().join("hub.wav"); fs::write(&f, b"drums, hub cut").unwrap(); f }, "x", &|_| {}).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    s.write(DRUMS, b"drums, my cut");
    *s.syncer.hub.downloads_failing.borrow_mut() = 1;
    assert!(matches!(s.syncer.run(&[], later(), || false, |_| {}), Err(Error::Network(_))));
    assert_eq!(s.read("Tiefgang/Nachtbus/Stems/Drums (lokal).wav"), b"drums, my cut");
    s.round();
    assert_eq!(s.read(DRUMS), b"drums, hub cut");
    assert_eq!(s.syncer.hub.state.borrow().projects[0].tracks[0].stems.len(), 1);
}

#[test]
fn a_crash_mid_round_does_not_trash_the_version_saved_over_before_it() {
    let mut s = setup(FakeHub { crash_at_upload: Some(2), ..FakeHub::new() });
    s.round();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    s.write(V1, b"mix one, louder");
    s.write("Tiefgang/Nachtbus/Versionen/Nachtbus Final.wav", b"mix two");
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s.syncer.run(&[], later(), || false, |_| {})));
    assert!(crashed.is_err());
    // The app starts again
    let hub = std::mem::replace(&mut s.syncer, Syncer::new(FakeHub::default(), &s.root, s._dir.path(), "a@band.de")).hub;
    s.syncer.hub = FakeHub { crash_at_upload: None, ..hub };
    s.round();
    // The first version (id v2) had its file renamed to "v2 Rough Mix.wav" before the crash; that must not count as deleted
    let ids: Vec<String> = s.syncer.hub.versions().iter().map(|v| v.id.clone()).collect();
    assert_eq!(ids, vec!["v2", "v4", "v5"], "{ids:?}");
    assert_eq!(s.read("Tiefgang/Nachtbus/Versionen/v2 Rough Mix.wav"), b"mix one, louder");
}

#[test]
fn a_crash_after_journaled_actions_keeps_what_they_did() {
    let mut s = setup(FakeHub { crash_at_upload: Some(2), ..FakeHub::new() });
    s.round();
    let first = s.syncer.hub.versions()[0].id.clone();
    // The stem goes up first and begins the journal; the version saved over after it is only in the journal
    s.write(DRUMS, b"drums, louder");
    s.write(V1, b"mix one, louder");
    s.write("Tiefgang/Nachtbus/Versionen/Nachtbus Final.wav", b"mix two");
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s.syncer.run(&[], later(), || false, |_| {})));
    assert!(crashed.is_err());
    let hub = std::mem::replace(&mut s.syncer, Syncer::new(FakeHub::default(), &s.root, s._dir.path(), "a@band.de")).hub;
    s.syncer.hub = FakeHub { crash_at_upload: None, ..hub };
    s.round();
    let versions = s.syncer.hub.versions();
    assert!(versions.iter().any(|v| v.id == first), "{versions:?}");
    assert_eq!(versions.len(), 3, "{versions:?}");
    assert_eq!(s.read(DRUMS), b"drums, louder");
    assert_eq!(s.read(V1), b"mix one");
    s.settled();
}

#[test]
fn regression_update_requested_during_transfer_waits_for_the_file_and_its_index() {
    let mut s = setup(FakeHub::new());
    let installing = std::cell::Cell::new(false);
    let report = s.syncer.run(&[], later(), || installing.get(), |_| installing.set(true)).unwrap();
    assert_eq!(report.downloaded.len(), 1);
    let file = index::file_for(s._dir.path(), &s.syncer.hub.origin(), &s.root);
    let entries = index::load(&file, &s.syncer.hub.origin(), "a@band.de", &s.root).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].path, DRUMS);
    s.syncer = Syncer::new(s.syncer.hub, &s.root, s._dir.path(), "a@band.de");
    let report = s.round();
    assert_eq!(report.downloaded.len(), 1);
    assert_eq!(s.read(V1), b"mix one");
    assert_eq!(s.read(DRUMS), b"drums");
    s.settled();
}

#[test]
fn renaming_a_version_changes_its_label() {
    let mut s = setup(FakeHub::new());
    s.round();
    fs::rename(s.root.join(V1), s.root.join("Tiefgang/Nachtbus/Versionen/v1 Final.wav")).unwrap();
    s.round();
    assert_eq!(s.syncer.hub.versions()[0].label.as_deref(), Some("Final"));
    s.settled();
    assert!(s.exists("Tiefgang/Nachtbus/Versionen/v1 Final.wav"));
}

#[test]
fn renaming_and_saving_over_a_version_brings_the_new_content_up() {
    let mut s = setup(FakeHub::new());
    s.round();
    let renamed = "Tiefgang/Nachtbus/Versionen/v1 Final.wav";
    fs::rename(s.root.join(V1), s.root.join(renamed)).unwrap();
    s.write(renamed, b"mix two");
    let report = s.round();
    assert_eq!(report.uploaded.len(), 1, "{report:?}");
    let versions = s.syncer.hub.versions();
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].label.as_deref(), Some("Final"));
    assert_eq!(s.syncer.hub.files.borrow()[&versions[0].id], b"mix two");
    s.settled();
}

#[test]
fn deleting_locally_empties_it_from_the_hub_unless_only_the_owner_may() {
    let mut s = setup(FakeHub::new());
    s.round();
    fs::remove_file(s.root.join(DRUMS)).unwrap();
    s.round();
    assert!(s.syncer.hub.state.borrow().projects[0].tracks[0].stems.is_empty());

    let mut s = setup(FakeHub { owner: false, ..FakeHub::new() });
    s.round();
    fs::remove_file(s.root.join(V1)).unwrap();
    let report = s.round();
    assert_eq!(report.problems.len(), 1);
    s.round();
    assert_eq!(s.read(V1), b"mix one");
}

#[test]
fn regression_a_missing_sync_folder_trashes_nothing_in_the_hub() {
    let mut s = setup(FakeHub::new());
    s.round();
    fs::remove_dir_all(&s.root).unwrap();
    assert!(s.syncer.run(&[], later(), || false, |_| {}).is_err());
    assert!(!s.root.exists());
    let state = s.syncer.hub.state.borrow();
    assert_eq!(state.projects[0].tracks[0].versions.len(), 1);
    assert_eq!(state.projects[0].tracks[0].stems.len(), 1);
}

#[test]
fn deleted_in_the_hub_leaves_the_folder() {
    let mut s = setup(FakeHub::new());
    s.round();
    s.syncer.hub.trash(Kind::Stem, "s3").unwrap();
    s.round();
    assert!(!s.exists(DRUMS));
    s.settled();
}

#[test]
fn a_stem_of_an_open_track_stays_and_the_local_file_moves_aside() {
    let hub = FakeHub { open_tracks: vec!["t1".into()], ..FakeHub::new() };
    let mut s = setup(hub);
    s.round();
    std::thread::sleep(std::time::Duration::from_millis(1100));
    s.write(DRUMS, b"drums, cut");
    let report = s.round();
    assert_eq!(report.problems[0].path, "Tiefgang/Nachtbus/Stems/Drums (lokal).wav");
    assert_eq!(s.read(DRUMS), b"drums");
    assert_eq!(s.read("Tiefgang/Nachtbus/Stems/Drums (lokal).wav"), b"drums, cut");
}

#[test]
fn a_second_conflict_keeps_the_first_safety_copy() {
    let hub = FakeHub { open_tracks: vec!["t1".into()], ..FakeHub::new() };
    let mut s = setup(hub);
    s.round();
    let aside = "Tiefgang/Nachtbus/Stems/Drums (lokal).wav";
    s.write(aside, b"first cut");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    s.write(DRUMS, b"second cut");
    let report = s.round();
    assert_eq!(report.problems[0].path, "Tiefgang/Nachtbus/Stems/Drums (lokal 2).wav");
    assert_eq!(s.read(aside), b"first cut");
    assert_eq!(s.read("Tiefgang/Nachtbus/Stems/Drums (lokal 2).wav"), b"second cut");
    assert_eq!(s.read(DRUMS), b"drums");
}

#[test]
fn an_unknown_file_moves_aside_before_the_hubs_file_comes_down() {
    let mut s = setup(FakeHub::new());
    s.write(DRUMS, b"my own drums");
    s.write("Tiefgang/Nachtbus/Stems/Drums (lokal).wav", b"older copy");
    s.round();
    assert_eq!(s.read(DRUMS), b"drums");
    assert_eq!(s.read("Tiefgang/Nachtbus/Stems/Drums (lokal).wav"), b"older copy");
    assert_eq!(s.read("Tiefgang/Nachtbus/Stems/Drums (lokal 2).wav"), b"my own drums");
}

#[test]
fn new_folders_become_projects_and_tracks_and_a_loose_mix_a_track() {
    let mut s = setup(FakeHub::new());
    s.round();
    s.write("Demos 2026/Skizze/Stems/Bass.wav", b"bass");
    s.write("Demos 2026/Skizze/Versionen/v1 Idee.wav", b"idea");
    s.write("Tiefgang/Kind sein.wav", b"kind");
    s.round();
    let state = s.syncer.hub.state.borrow().clone();
    let demos = state.projects.iter().find(|p| p.name == "Demos 2026").unwrap();
    assert_eq!(demos.tracks.len(), 1);
    assert_eq!(demos.tracks[0].stems[0].name, "Bass");
    assert!(state.projects[0].tracks.iter().any(|t| t.name == "Kind sein"));
    assert!(s.exists("Tiefgang/Kind sein/Versionen/v1 Kind sein.wav"));
    assert_eq!(sha256(&s.root.join("Demos 2026/Skizze/Stems/Bass.wav")).unwrap(), sha(b"bass"));
    s.settled();
}

#[test]
fn a_new_folder_starts_without_the_old_folders_history() {
    let mut s = setup(FakeHub::new());
    s.round();
    let new_root = s._dir.path().join("New Music Hub");
    let hub = std::mem::replace(&mut s.syncer, Syncer::new(FakeHub::default(), &new_root, s._dir.path(), "a@band.de")).hub;
    s.syncer.hub = hub;
    let report = s.round();
    assert_eq!(report.downloaded.len(), 2);
    assert_eq!(s.syncer.hub.versions().len(), 1);
    assert!(!s.syncer.hub.state.borrow().projects[0].tracks[0].stems.is_empty());
    assert!(s.exists(V1) && new_root.join(V1).exists());
}

#[test]
fn another_hub_starts_without_this_hubs_history() {
    let mut s = setup(FakeHub::new());
    s.round();
    let index = s._dir.path().to_path_buf();
    s.syncer = Syncer::new(FakeHub { origin: "other".into(), ..Default::default() }, &s.root, &index, "a@band.de");
    s.round();
    assert_eq!(s.read(V1), b"mix one");
    assert_eq!(s.syncer.hub.state.borrow().projects.len(), 1, "the folder's content went up to the other hub");
}

#[test]
fn a_folder_synced_for_another_account_is_left_alone() {
    let mut s = setup(FakeHub::new());
    s.round();
    let index = s._dir.path().to_path_buf();
    let hub = std::mem::replace(&mut s.syncer, Syncer::new(FakeHub::default(), &s.root, &index, "b@band.de")).hub;
    // B sees nothing of A's projects: with A's index it would trash them, without one upload them
    *hub.state.borrow_mut() = Default::default();
    s.syncer.hub = hub;
    let refused = s.syncer.run(&[], later(), || false, |_| {});
    assert!(matches!(refused, Err(Error::Io(ref e)) if e.to_string().contains("a@band.de")), "{refused:?}");
    assert_eq!(s.read(V1), b"mix one");
    assert!(s.syncer.hub.state.borrow().projects.is_empty());
}

#[test]
fn a_folder_stays_another_accounts_after_syncing_a_folder_of_ones_own() {
    let mut s = setup(FakeHub::new());
    s.round();
    let index = s._dir.path().to_path_buf();
    let own = s._dir.path().join("Music Hub (b@band.de)");
    let hub = std::mem::replace(&mut s.syncer, Syncer::new(FakeHub::default(), &own, &index, "b@band.de")).hub;
    *hub.state.borrow_mut() = Default::default();
    s.syncer.hub = hub;
    s.round();
    let hub = std::mem::replace(&mut s.syncer, Syncer::new(FakeHub::default(), &s.root, &index, "b@band.de")).hub;
    s.syncer.hub = hub;
    assert!(s.syncer.run(&[], later(), || false, |_| {}).is_err());
    assert!(s.syncer.hub.state.borrow().projects.is_empty(), "A's files went up to B");
}

#[test]
fn the_single_index_from_before_carries_over() {
    let mut s = setup(FakeHub::new());
    s.round();
    let dir = s._dir.path().to_path_buf();
    let file = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).find(|p| p.file_name().unwrap().to_string_lossy().starts_with("index-")).unwrap();
    fs::rename(file, dir.join("index.json")).unwrap();
    let hub = std::mem::replace(&mut s.syncer, Syncer::new(FakeHub::default(), &s.root, &dir, "a@band.de")).hub;
    s.syncer.hub = hub;
    assert!(!dir.join("index.json").exists());
    // With the old index a deletion is known as one; without it the stem would come down again
    fs::remove_file(s.root.join(DRUMS)).unwrap();
    let report = s.round();
    assert!(report.downloaded.is_empty() && !s.exists(DRUMS), "{report:?}");
}

#[test]
fn regression_the_index_from_before_stays_with_its_folder_when_another_one_opens_first() {
    let mut s = setup(FakeHub::new());
    s.round();
    let dir = s._dir.path().to_path_buf();
    fs::rename(index::file_for(&dir, &s.syncer.hub.origin(), &s.root), dir.join("index.json")).unwrap();
    let other = Syncer::new(FakeHub::default(), &dir.join("Other"), &dir, "a@band.de");
    drop(other);
    assert!(dir.join("index.json").exists());
    s.syncer = Syncer::new(std::mem::take(&mut s.syncer.hub), &s.root, &dir, "a@band.de");
    assert!(!dir.join("index.json").exists());
    fs::remove_file(s.root.join(DRUMS)).unwrap();
    let report = s.round();
    assert!(report.downloaded.is_empty() && !s.exists(DRUMS), "{report:?}");
}

#[test]
fn an_index_from_before_accounts_belongs_to_whoever_syncs_next() {
    let mut s = setup(FakeHub::new());
    let index = s._dir.path().to_path_buf();
    let hub = std::mem::replace(&mut s.syncer, Syncer::new(FakeHub::default(), &s.root, &index, "")).hub;
    s.syncer.hub = hub;
    s.round();
    let hub = std::mem::replace(&mut s.syncer, Syncer::new(FakeHub::default(), &s.root, &index, "a@band.de")).hub;
    s.syncer.hub = hub;
    s.settled();
}

#[test]
fn a_project_named_like_an_excluded_one_stays_out_of_its_folder() {
    let hub = FakeHub::new();
    let twin = hub.create_project("Tiefgang").unwrap();
    let t = hub.add_track(&twin, "Nachtbus");
    hub.add_version(&t, b"twin mix", Some("Rough Mix"), None);
    let mut s = setup(hub);
    s.write(V1, b"my own file");
    let report = s.syncer.run(&[twin], later(), || false, |_| {}).unwrap();
    assert_eq!(s.read(V1), b"my own file");
    assert!(report.downloaded.is_empty());
    assert!(report.skipped.contains(&("Tiefgang".into(), SkipReason::Collision)), "{report:?}");
}

#[test]
fn an_excluded_project_is_left_alone() {
    let mut s = setup(FakeHub::new());
    s.syncer.run(&["p1".into()], later(), || false, |_| {}).unwrap();
    assert!(!s.exists(V1));
    s.write("Tiefgang/Notiz.wav", b"x");
    s.syncer.run(&["p1".into()], later(), || false, |_| {}).unwrap();
    assert_eq!(s.syncer.hub.state.borrow().projects.len(), 1);
    assert!(s.exists("Tiefgang/Notiz.wav"));
}

#[test]
fn regression_an_excluded_project_renamed_in_the_hub_keeps_its_local_files() {
    let mut s = setup(FakeHub::new());
    s.round();
    s.syncer.hub.state.borrow_mut().projects[0].name = "Tiefgang 2024".into();
    let report = s.syncer.run(&["p1".into()], later(), || false, |_| {}).unwrap();
    assert!(report.problems.is_empty(), "{report:?}");
    assert_eq!(s.read(V1), b"mix one");
    assert_eq!(s.read(DRUMS), b"drums");
    s.round();
    assert_eq!(s.read("Tiefgang 2024/Nachtbus/Versionen/v1 Rough Mix.wav"), b"mix one");
    assert!(!s.exists(V1));
}

#[test]
fn every_transfer_reports_its_progress_from_zero_to_its_size() {
    let mut s = setup(FakeHub::new());
    let seen = RefCell::new(vec![]);
    s.syncer.run(&[], later(), || false, |p| seen.borrow_mut().push(p.clone())).unwrap();
    let downloads = seen.take();
    for file in 1..=2 {
        let steps: Vec<_> = downloads.iter().filter(|p| p.file == file).collect();
        assert!(steps.iter().all(|p| !p.upload && p.files == 2 && p.total > 0), "{downloads:?}");
        assert_eq!(steps.first().unwrap().done, 0);
        assert_eq!(steps.last().unwrap().done, steps.last().unwrap().total);
    }

    s.write("Tiefgang/Nachtbus/Versionen/Nachtbus Final.wav", b"mix two");
    s.write("Tiefgang/Nachtbus/Stems/Bass.wav", b"bass");
    s.syncer.run(&[], later(), || false, |p| seen.borrow_mut().push(p.clone())).unwrap();
    let uploads = seen.take();
    for (path, size) in [("Tiefgang/Nachtbus/Versionen/Nachtbus Final.wav", 7), ("Tiefgang/Nachtbus/Stems/Bass.wav", 4)] {
        let steps: Vec<_> = uploads.iter().filter(|p| p.path == path).collect();
        assert!(!steps.is_empty() && steps.iter().all(|p| p.upload && p.total == size && p.files == 2), "{uploads:?}");
        assert_eq!(steps.first().unwrap().done, 0);
        assert_eq!(steps.last().unwrap().done, size);
    }
    let mut numbers: Vec<_> = uploads.iter().map(|p| p.file).collect();
    numbers.dedup();
    numbers.sort();
    assert_eq!(numbers, [1, 2], "{uploads:?}");
}

#[test]
fn regression_case_only_folder_rename_keeps_ids_and_uses_the_local_folder() {
    let mut s = setup(FakeHub::new());
    s.round();
    fs::rename(s.root.join("Tiefgang"), s.root.join("tiefgang")).unwrap();
    s.settled();
    assert_eq!(s.syncer.hub.versions()[0].id, "v2");
    assert_eq!(s.syncer.hub.state.borrow().projects[0].tracks[0].stems[0].id, "s3");
    s.syncer.hub.add_stem("t1", "Bass", b"bass");
    s.round();
    assert_eq!(s.read("tiefgang/Nachtbus/Stems/Bass.wav"), b"bass");
    s.settled();
    fs::remove_file(s.root.join(DRUMS.replace("Tiefgang", "tiefgang"))).unwrap();
    s.round();
    assert_eq!(s.syncer.hub.state.borrow().projects[0].tracks[0].stems.len(), 1);
}

#[test]
fn regression_crash_during_conflict_download_keeps_the_hub_stem() {
    for locked in [false, true] {
        let mut s = setup(FakeHub::new());
        s.round();
        let other = s._dir.path().join("hub.wav");
        fs::write(&other, b"hub cut").unwrap();
        if locked {
            s.syncer.hub.open_tracks.push("t1".into());
        } else {
            s.syncer.hub.replace_stem("t1", "s3", &other, "x", &|_| {}).unwrap();
        }
        s.write(DRUMS, b"my own cut");
        let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            s.syncer.run(&[], later(), || false, |p| {
                if !p.upload && p.done > 0 {
                    panic!("crash");
                }
            })
        }));
        assert!(crashed.is_err());
        s.syncer = Syncer::new(s.syncer.hub, &s.root, s._dir.path(), "a@band.de");
        s.round();
        assert_eq!(s.syncer.hub.state.borrow().projects[0].tracks[0].stems.len(), 1);
        assert_eq!(s.read(DRUMS), if locked { &b"drums"[..] } else { b"hub cut" });
        assert_eq!(s.read("Tiefgang/Nachtbus/Stems/Drums (lokal).wav"), b"my own cut");
        s.settled();
    }
}

#[test]
fn regression_lowercase_folders_keep_relabels_and_new_bounces_in_place() {
    let mut s = setup(FakeHub::new());
    s.round();
    let track = s.root.join("Tiefgang/Nachtbus");
    fs::rename(track.join("Versionen"), track.join("versionen")).unwrap();
    fs::rename(track.join("Stems"), track.join("stems")).unwrap();
    fs::rename(track.join("versionen/v1 Rough Mix.wav"), track.join("versionen/v1 Final.wav")).unwrap();
    fs::write(track.join("stems/Bass.wav"), b"bass").unwrap();
    let report = s.round();
    assert_eq!(report.uploaded, ["Tiefgang/Nachtbus/stems/Bass.wav"]);
    assert_eq!(s.syncer.hub.versions()[0].label.as_deref(), Some("Final"));
    s.settled();
}

#[test]
fn regression_logic_regions_arriving_across_rounds_do_not_become_mix_versions() {
    let mut s = setup(FakeHub::new());
    for i in [1, 5, 3, 4, 2, 7, 6] {
        let file = format!("_Untitled_{i}#01.wav");
        s.write(&format!("Band/Song/{file}"), &[i; 8]);
        let report = s.round();
        assert_eq!(report.uploaded, [format!("Band/Song/Stems/{file}")]);
        assert_eq!(s.read(&report.uploaded[0]), [i; 8]);
    }
    s.settled();
    let state = s.syncer.hub.state.borrow();
    let song = &state.projects.iter().find(|p| p.name == "Band").unwrap().tracks[0];
    assert_eq!(song.stems.len(), 7);
    assert!(song.versions.is_empty());
}

#[test]
fn regression_detected_stems_do_not_duplicate_or_overwrite_existing_stems() {
    let mut s = setup(FakeHub::new());
    s.round();
    let song = s.root.join("Tiefgang/Nachtbus");
    fs::rename(song.join("Stems"), song.join("stems")).unwrap();
    s.write("Tiefgang/Nachtbus/Drums.wav", b"new drums");
    s.write("Tiefgang/Nachtbus/02 Bass.wav", b"bass");
    let report = s.round();
    assert_eq!(report.uploaded, ["Tiefgang/Nachtbus/stems/02 Bass.wav"]);
    assert!(report.skipped.contains(&("Tiefgang/Nachtbus/Drums.wav".into(), SkipReason::Collision)));
    assert_eq!(s.read("Tiefgang/Nachtbus/stems/Drums.wav"), b"drums");
    assert_eq!(s.read("Tiefgang/Nachtbus/Drums.wav"), b"new drums");
    s.settled();
}

#[cfg(unix)]
#[test]
fn regression_detected_stems_stay_out_of_linked_folders() {
    let mut s = setup(FakeHub::new());
    s.write("Band/Song/Kick.wav", b"kick");
    std::os::unix::fs::symlink(s._dir.path(), s.root.join("Band/Song/Stems")).unwrap();
    let report = s.round();
    assert!(report.uploaded.is_empty());
    assert!(s.exists("Band/Song/Kick.wav"));
    assert!(!s._dir.path().join("Kick.wav").exists());
}

use musichub_sync_core::song::Song;

fn linked() -> (Setup, Song) {
    let mut s = setup(FakeHub::new());
    s.root = s._dir.path().canonicalize().unwrap().join("Records/Artist/Album/Side/Song");
    for dir in ["Stems", "Versionen"] {
        fs::create_dir_all(s.root.join(dir)).unwrap();
    }
    let song = Song { folder: s.root.clone(), project_id: "p1".into(), track_id: "t1".into(), since: Some(0), ..Song::default() };
    (s, song)
}

impl Setup {
    fn songs(&mut self, song: &Song) -> musichub_sync_core::run::Report {
        self.syncer.songs(std::slice::from_ref(song), None, later(), || false, |_| {}).unwrap()
    }
}

#[test]
fn linked_song_adopts_existing_ids_and_syncs_only_direct_audio() {
    let (mut s, song) = linked();
    let other = s.syncer.hub.add_track("p1", "Other");
    s.syncer.hub.add_stem(&other, "Extra", b"unrelated");
    s.syncer.hub.track_mut("t1", |t| t.versions[0].sha256 = None);
    for path in ["private.wav", "Test.logicx/Media/In.wav", "Audio Files/A.wav", "Stems/nested/x.wav", "Versionen/info.txt"] {
        s.write(path, b"private");
    }
    s.write("Versionen/Mix.wav", b"mix one");
    s.write("Stems/Kit.wav", b"drums");
    let r = s.songs(&song);
    assert!(r.uploaded.is_empty() && r.downloaded.is_empty() && r.problems.is_empty(), "{r:?}");
    let (_, entries) = song.index(s._dir.path(), "", "a@band.de").unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().any(|e| e.remote_id == "s3" && e.path == "Stems/Kit.wav"));
    s.write("Stems/Kit.wav", b"changed");
    s.write("Versionen/new.wav", b"new mix");
    let r = s.songs(&song);
    assert_eq!(r.uploaded.len(), 2, "{r:?}");
    assert_eq!(s.syncer.hub.files.borrow()["s3"], b"changed");
    assert_eq!(s.syncer.hub.versions().len(), 2);
    s.syncer.hub.add_stem("t1", "Vocal", b"voice");
    let r = s.songs(&song);
    assert!(r.uploaded.is_empty(), "{r:?}");
    assert_eq!(s.read("Stems/Vocal.wav"), b"voice");
    assert!(!s.exists("Stems/Extra.wav"));
    assert_eq!(s.read("private.wav"), b"private");
}

#[test]
fn linked_song_conflict_keeps_both_and_missing_folders_never_delete() {
    let (mut s, song) = linked();
    assert_eq!(s.songs(&song).downloaded.len(), 2);
    s.write("Stems/Drums.wav", b"local");
    s.write("Stems/Drums (lokal).wav", b"first");
    s.syncer.hub.files.borrow_mut().insert("s3".into(), b"other".to_vec());
    s.syncer.hub.track_mut("t1", |t| t.stems[0].sha256 = Some(sha(b"other")));
    assert_eq!(s.songs(&song).problems.len(), 1);
    assert_eq!(s.read("Stems/Drums.wav"), b"other");
    assert_eq!(s.read("Stems/Drums (lokal).wav"), b"first");
    assert_eq!(s.read("Stems/Drums (lokal 2).wav"), b"local");
    fs::rename(s.root.join("Stems"), s.root.join("Moved")).unwrap();
    assert_eq!(s.songs(&song).problems.len(), 1);
    assert!(!s.exists("Stems"));
    fs::rename(&s.root, s.root.with_file_name("Moved")).unwrap();
    assert_eq!(s.songs(&song).problems.len(), 1);
    assert!(!s.root.exists());
    assert_eq!(s.syncer.hub.files.borrow()["s3"], b"other");
}

#[test]
fn linked_song_rejects_duplicate_bindings_wrong_account_and_missing_track() {
    let (mut s, song) = linked();
    let other = s.syncer.hub.add_track("p1", "Other");
    let second = Song { track_id: other, ..song.clone() };
    assert!(second.validate(std::slice::from_ref(&song), None).is_err());
    assert!(song.validate(&[], Some(&song.folder)).is_err());
    let (_, same_track) = linked();
    assert!(song.validate(&[same_track], None).is_err());
    song.prepare(s._dir.path(), "", "a@band.de").unwrap();
    assert!(second.index(s._dir.path(), "", "someone else").is_err());
    assert_eq!(s.songs(&song).downloaded.len(), 2);
    assert!(song.index(s._dir.path(), "", "someone else").is_err());
    assert!(second.index(s._dir.path(), "", "a@band.de").unwrap().1.is_empty());
    s.syncer.hub.state.borrow_mut().projects.clear();
    assert_eq!(s.songs(&song).problems.len(), 1);
    assert_eq!(s.read("Stems/Drums.wav"), b"drums");
}

#[cfg(unix)]
#[test]
fn linked_song_refuses_symlinks() {
    let (mut s, song) = linked();
    s.write("Test.logicx/Media/in.wav", b"private");
    std::os::unix::fs::symlink(s.root.join("Test.logicx/Media/in.wav"), s.root.join("Stems/in.wav")).unwrap();
    let r = s.songs(&song);
    assert!(r.uploaded.is_empty() && !r.problems.is_empty());
}

#[test]
fn first_link_reviews_additional_files_by_content_before_any_upload() {
    let (mut s, mut song) = linked();
    song.since = None;
    s.write("Stems/Kit.wav", b"drums");
    s.write("Stems/Extra.wav", b"extra");
    s.write("Raw.wav", b"private");
    s.write("Mix 01.wav", b"bounce");
    let r = s.songs(&song);
    assert!(r.uploaded.is_empty());
    assert_eq!(r.pending.len(), 3);
    assert!(r.pending.iter().any(|c| c.path == "Raw.wav" && c.kind.is_none()));
    assert!(r.pending.iter().any(|c| c.path == "Mix 01.wav" && c.kind == Some(Kind::Version)));
    song.choices = r.pending;
    song.since = Some(0);
    s.write("Stems/Extra.wav", b"other content");
    let r = s.songs(&song);
    assert_eq!(r.uploaded, ["Mix 01.wav"]);
    assert_eq!(r.pending.len(), 1);
    assert_eq!(r.pending[0].path, "Stems/Extra.wav");
    assert_eq!(s.syncer.hub.versions().len(), 2);
    assert_eq!(s.read("Raw.wav"), b"private");
}

#[test]
fn regression_steffi_demo_in_nested_mirror_links_eight_regions_then_revises_the_same_ids() {
    let mut s = setup(FakeHub::new());
    let mirror = s.root.clone();
    s.root = mirror.join("Daddy Longleg/Demos/Steffi Demo");
    let channels = [1, 2, 3, 4, 5, 6, 7, 11];
    let write = |s: &Setup, suffix: &str, gain: u8| {
        for channel in channels {
            let samples = (0..800).flat_map(|i| {
                let phase = i as f32 * channel as f32 * gain as f32 * 0.1;
                ((phase.sin() * 1500.) as i16).to_le_bytes()
            });
            let mut wav = b"RIFF\x64\x06\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x40\x06\0\0".to_vec();
            wav.extend(samples);
            s.write(&format!("_Steffi Demo_{channel}#01{suffix}.wav"), &wav);
        }
    };
    write(&s, "", 0);
    write(&s, "_1", 1);
    let r = s.round();
    assert!(r.uploaded.is_empty());
    assert_eq!(r.skipped.iter().filter(|(_, reason)| *reason == SkipReason::Unplaced).count(), 16);
    let id = s.syncer.hub.add_track("p1", "Steffi Demo");
    let mut song = Song { folder: s.root.canonicalize().unwrap(), project_id: "p1".into(), track_id: id.clone(), ..Song::default() };
    song.validate(&[], Some(&mirror)).unwrap();
    song.prepare(s._dir.path(), "", "a@band.de").unwrap();
    let first = s.songs(&song);
    assert_eq!(first.pending.len(), 16, "{first:?}");
    assert!(first.uploaded.is_empty());
    for c in &first.pending {
        assert_eq!(c.kind, c.path.ends_with("#01_1.wav").then_some(Kind::Stem));
    }
    song.choices = first.pending;
    song.since = Some(later());
    let r = s.songs(&song);
    assert_eq!(r.uploaded.len(), 8, "{r:?}");
    let ids = s.syncer.hub.track_mut(&id, |t| t.stems.clone());
    assert_eq!(ids.len(), 8);
    assert!(s.songs(&song).uploaded.is_empty());
    write(&s, "_2", 2);
    let second = s.songs(&song);
    assert!(second.uploaded.is_empty());
    assert_eq!(second.pending.len(), 8);
    song.choices.extend(second.pending);
    assert_eq!(s.songs(&song).uploaded.len(), 8);
    let revisions = s.syncer.hub.track_mut(&id, |t| t.stems.clone());
    assert_eq!(revisions.len(), 8);
    for (a, b) in ids.iter().zip(revisions) {
        assert_eq!(a.id, b.id);
        assert_ne!(a.sha256, b.sha256);
    }
    assert!(s.songs(&song).uploaded.is_empty());
    for channel in channels {
        assert!(s.exists(&format!("_Steffi Demo_{channel}#01.wav")));
        assert!(s.exists(&format!("_Steffi Demo_{channel}#01_1.wav")));
    }
}
