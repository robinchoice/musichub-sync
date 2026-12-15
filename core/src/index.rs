// What both sides held after the last sync, kept in the app's data folder and never in the sync folder:
// a manifest that syncs along can lose entries and silently undo the sync.
// The index belongs to one folder on one hub: read for another folder or hub it would report files as deleted.
// It also belongs to one account: another account's view of the folder would trash what it can't see, so a
// folder synced for someone else is refused, not taken over.
//
// Within a round every action's changes have to be on disk before the next action starts, or a crash leaves an
// index that calls a renamed file deleted. Writing the whole index each time costs O(index) per action, so the
// round writes it once, at its first change, and appends every later change to a journal next to it. The journal
// names the index it continues; lines for another one are left over from a crash and ignored.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::plan::IndexEntry;

#[derive(Serialize, Deserialize)]
struct Stored {
    hub: String,
    // Empty in indexes from before accounts were recorded; the next account to sync takes them over
    #[serde(default)]
    account: String,
    root: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    entries: Option<Vec<IndexEntry>>,
    // While a round runs. Kept apart from `entries` so an app from before the journal refuses the index
    // instead of syncing on the part of it that predates the journal.
    #[serde(skip_serializing_if = "Option::is_none")]
    journaled: Option<Journaled>,
}

#[derive(Serialize, Deserialize)]
struct Journaled {
    journal: String,
    entries: Vec<IndexEntry>,
}

// A change the sync round makes to the index
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Change {
    Recase(std::collections::HashMap<String, String>),
    Forget(String),
    // Replaces what the index held for the entry's path
    Put(IndexEntry),
}

impl Change {
    pub(crate) fn apply(&self, entries: &mut Vec<IndexEntry>) {
        match self {
            Change::Recase(paths) => {
                for entry in entries {
                    if let Some(path) = paths.get(&entry.path) {
                        entry.path.clone_from(path);
                    }
                }
            }
            Change::Forget(path) => entries.retain(|e| e.path != *path),
            Change::Put(entry) => {
                entries.retain(|e| e.path != entry.path);
                entries.push(entry.clone());
            }
        }
    }
}

// One line of the journal: the changes of one action, so an action counts whole or not at all
#[derive(Serialize, Deserialize)]
struct Line<C> {
    of: String,
    changes: C,
}

fn journal_of(file: &Path) -> PathBuf {
    file.with_extension("journal")
}

// One index per hub and folder in `dir`: syncing another folder leaves this one's history and account in place
pub fn file_for(dir: &Path, hub: &str, root: &Path) -> PathBuf {
    let key = format!("{:x}", Sha256::digest(format!("{hub}\n{}", root.to_string_lossy())));
    dir.join(format!("index-{}.json", &key[..16]))
}

// The index in `file` if it was written for this hub and folder
fn read_own(file: &Path, hub: &str, root: &Path) -> io::Result<Option<Stored>> {
    let text = match fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let stored: Stored = serde_json::from_str(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok((stored.hub == hub && stored.root == root.to_string_lossy()).then_some(stored))
}

// Whether the index in `file` was written for this hub and folder
pub fn is_for(file: &Path, hub: &str, root: &Path) -> bool {
    matches!(read_own(file, hub, root), Ok(Some(_)))
}

// Empty for a hub or folder the index doesn't belong to, an error for a folder synced for another account
pub fn load(file: &Path, hub: &str, account: &str, root: &Path) -> io::Result<Vec<IndexEntry>> {
    let Some(stored) = read_own(file, hub, root)? else { return Ok(Vec::new()) };
    if !stored.account.is_empty() && stored.account != account {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("Dieser Ordner wird für {} abgeglichen, wähl für dieses Konto einen anderen", stored.account),
        ));
    }
    match (stored.entries, stored.journaled) {
        (_, Some(Journaled { journal, mut entries })) => {
            replay(&journal_of(file), &journal, &mut entries)?;
            Ok(entries)
        }
        (Some(entries), None) => Ok(entries),
        (None, None) => Err(io::Error::new(io::ErrorKind::InvalidData, "index without entries")),
    }
}

// Applies the journal's lines for `journal`. A line cut off by a crash ends it: its action counts as not done.
fn replay(file: &Path, journal: &str, entries: &mut Vec<IndexEntry>) -> io::Result<()> {
    let bytes = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        let Ok(line) = serde_json::from_slice::<Line<Vec<Change>>>(line) else { break };
        if line.of == journal {
            line.changes.iter().for_each(|c| c.apply(entries));
        }
    }
    Ok(())
}

// Written next to the target and renamed over it, so a crash never leaves half an index. The journal goes after.
fn write(file: &Path, stored: &Stored) -> io::Result<()> {
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension("tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(stored)?)?;
    fs::rename(tmp, file)?;
    match fs::remove_file(journal_of(file)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

pub fn save(file: &Path, hub: &str, account: &str, root: &Path, entries: Vec<IndexEntry>) -> io::Result<()> {
    let root = root.to_string_lossy().into_owned();
    write(file, &Stored { hub: hub.into(), account: account.into(), root, entries: Some(entries), journaled: None })
}

// Saves the index as the start of a new journal and returns the journal's name for `append`
pub(crate) fn begin(file: &Path, hub: &str, account: &str, root: &Path, entries: Vec<IndexEntry>) -> io::Result<String> {
    static STARTED: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let journal = format!("{now}-{}-{}", std::process::id(), STARTED.fetch_add(1, Ordering::Relaxed));
    let root = root.to_string_lossy().into_owned();
    let journaled = Some(Journaled { journal: journal.clone(), entries });
    write(file, &Stored { hub: hub.into(), account: account.into(), root, entries: None, journaled })?;
    Ok(journal)
}

// One action's changes as one line, written in one go
pub(crate) fn append(file: &Path, journal: &str, changes: &[Change]) -> io::Result<()> {
    let mut line = serde_json::to_vec(&Line { of: journal.to_string(), changes })?;
    line.push(b'\n');
    OpenOptions::new().create(true).append(true).open(journal_of(file))?.write_all(&line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::Kind;

    fn entry(path: &str) -> IndexEntry {
        IndexEntry { path: path.into(), kind: Kind::Stem, remote_id: format!("id-{path}"), size: 1, modified: 1, sha256: None }
    }

    fn paths(entries: &[IndexEntry]) -> Vec<&str> {
        entries.iter().map(|e| e.path.as_str()).collect()
    }

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sync");
        let file = file_for(dir.path(), "hub", &root);
        (dir, file, root)
    }

    #[test]
    fn the_journal_continues_the_index_it_was_begun_with() {
        let (_dir, file, root) = setup();
        let journal = begin(&file, "hub", "a", &root, vec![entry("a"), entry("b")]).unwrap();
        append(&file, &journal, &[Change::Forget("a".into()), Change::Put(entry("c"))]).unwrap();
        append(&file, &journal, &[Change::Put(entry("b"))]).unwrap();
        assert_eq!(paths(&load(&file, "hub", "a", &root).unwrap()), ["c", "b"]);
        save(&file, "hub", "a", &root, vec![entry("d")]).unwrap();
        assert!(!journal_of(&file).exists());
        assert_eq!(paths(&load(&file, "hub", "a", &root).unwrap()), ["d"]);
    }

    #[test]
    fn a_line_cut_off_by_a_crash_counts_as_not_written() {
        let (_dir, file, root) = setup();
        let journal = begin(&file, "hub", "a", &root, vec![entry("a")]).unwrap();
        append(&file, &journal, &[Change::Put(entry("b"))]).unwrap();
        append(&file, &journal, &[Change::Forget("a".into()), Change::Put(entry("c"))]).unwrap();
        let bytes = fs::read(journal_of(&file)).unwrap();
        fs::write(journal_of(&file), &bytes[..bytes.len() - 5]).unwrap();
        assert_eq!(paths(&load(&file, "hub", "a", &root).unwrap()), ["a", "b"]);
    }

    #[test]
    fn lines_of_an_earlier_journal_are_ignored() {
        // A crash between writing the new index and removing the old journal
        let (_dir, file, root) = setup();
        let first = begin(&file, "hub", "a", &root, vec![entry("a")]).unwrap();
        append(&file, &first, &[Change::Forget("a".into())]).unwrap();
        let stale = fs::read(journal_of(&file)).unwrap();
        let second = begin(&file, "hub", "a", &root, vec![entry("a")]).unwrap();
        assert_ne!(first, second);
        fs::write(journal_of(&file), stale).unwrap();
        append(&file, &second, &[Change::Put(entry("b"))]).unwrap();
        assert_eq!(paths(&load(&file, "hub", "a", &root).unwrap()), ["a", "b"]);
        // An app from before the journal saves without one: what is left of it never comes back
        save(&file, "hub", "a", &root, vec![entry("x")]).unwrap();
        fs::write(journal_of(&file), format!("{}\n", serde_json::to_string(&Line { of: second, changes: [Change::Forget("x".into())] }).unwrap())).unwrap();
        assert_eq!(paths(&load(&file, "hub", "a", &root).unwrap()), ["x"]);
    }

    #[test]
    fn an_app_from_before_the_journal_refuses_an_index_mid_round_but_reads_one_after_it() {
        #[derive(Deserialize)]
        #[allow(dead_code)]
        struct Before {
            hub: String,
            root: String,
            entries: Vec<IndexEntry>,
        }
        let (_dir, file, root) = setup();
        begin(&file, "hub", "a", &root, vec![entry("a")]).unwrap();
        assert!(serde_json::from_slice::<Before>(&fs::read(&file).unwrap()).is_err());
        save(&file, "hub", "a", &root, vec![]).unwrap();
        assert!(serde_json::from_slice::<Before>(&fs::read(&file).unwrap()).unwrap().entries.is_empty());
    }

    #[test]
    fn a_journal_does_not_open_a_folder_to_another_account() {
        let (_dir, file, root) = setup();
        let journal = begin(&file, "hub", "a", &root, vec![entry("a")]).unwrap();
        append(&file, &journal, &[Change::Put(entry("b"))]).unwrap();
        assert_eq!(load(&file, "hub", "b", &root).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert!(load(&file, "other hub", "a", &root).unwrap().is_empty());
    }
}
