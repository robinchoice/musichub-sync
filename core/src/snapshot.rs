use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Seek};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

pub const SINGLE_UPLOAD_LIMIT: u64 = 500 * 1024 * 1024;
pub(crate) const LIMIT: u64 = 8 * 1024 * 1024 * 1024;
pub(crate) const TOO_LARGE: &str = "ZIP über 8 GiB, kein Upload / ZIP exceeds 8 GiB, no upload";

type Manifest = BTreeMap<String, (bool, u64, SystemTime)>;

fn contents(root: &Path, path: &Path, files: &mut Manifest) -> io::Result<()> {
    let meta = path.symlink_metadata()?;
    if !(meta.is_dir() || meta.is_file()) {
        return Err(io::Error::other("Links oder Spezialdateien / Links or special files"));
    }
    let mut parts = vec![];
    for part in path.strip_prefix(root).unwrap() {
        let name = part.to_str().ok_or_else(|| io::Error::other("Invalid UTF-8"))?;
        if name.contains(['\\', ':']) || name.ends_with([' ', '.']) {
            return Err(io::Error::other("Invalid ZIP path"));
        }
        parts.push(name);
    }
    files.insert(parts.join("/"), (meta.is_dir(), meta.len(), meta.modified()?));
    if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            contents(root, &entry?.path(), files)?;
        }
    }
    Ok(())
}

pub fn archive(root: &Path) -> io::Result<(String, File)> {
    let mut packages = vec![];
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if !path.file_name().unwrap().to_string_lossy().starts_with('.')
            && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("logicx"))
        {
            packages.push(path);
        }
    }
    let [package] = packages.as_slice() else {
        return Err(io::Error::other("Genau ein .logicx-Paket im Songordner nötig / Need exactly one .logicx package"));
    };
    let mut files = Manifest::new();
    contents(root, package, &mut files)?;
    if !package.is_dir() || !files.iter().any(|(name, (dir, len, _))| !dir && *len > 0 && name.ends_with("/ProjectData")) {
        return Err(io::Error::other("Unvollständiges Logic-Paket / Incomplete Logic package"));
    }
    if files.values().filter(|(dir, _, _)| !dir).map(|(_, size, _)| size).sum::<u64>() >= LIMIT {
        return Err(io::Error::other(TOO_LARGE));
    }
    let mut zip = ZipWriter::new(tempfile::tempfile()?);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (name, &(dir, size, _)) in &files {
        if dir {
            zip.add_directory(name, options)?;
        } else {
            let path = root.join(name);
            if !path.symlink_metadata()?.is_file() || !path.canonicalize()?.starts_with(package) {
                return Err(io::Error::other("Invalid project path"));
            }
            zip.start_file(name, options.large_file(size >= u32::MAX as u64))?;
            io::copy(&mut File::open(path)?, &mut zip)?;
        }
    }
    let mut file = zip.finish()?;
    let mut after = Manifest::new();
    contents(root, package, &mut after)?;
    if files != after {
        return Err(io::Error::other("Projekt geändert, bitte schließen / Project changed, please close it"));
    }
    if file.metadata()?.len() > LIMIT {
        return Err(io::Error::other(TOO_LARGE));
    }
    file.rewind()?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let name = package.file_stem().unwrap().to_string_lossy().chars().take(48).collect::<String>();
    Ok((format!("{name}-{stamp}.logicx.zip"), file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "writes a 7 GiB temporary ZIP"]
    fn zip64_preserves_a_large_recording_and_the_following_entry() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let package = root.join("Test.logicx");
        fs::create_dir(&package).unwrap();
        let size = 7 * 1024 * 1024 * 1024;
        File::create(package.join("Audio")).unwrap().set_len(size).unwrap();
        fs::write(package.join("ProjectData"), b"data").unwrap();
        let (_, file) = archive(&root).unwrap();
        let mut zip = zip::ZipArchive::new(file).unwrap();
        assert_eq!(zip.by_name("Test.logicx/Audio").unwrap().size(), size);
        assert_eq!(io::read_to_string(zip.by_name("Test.logicx/ProjectData").unwrap()).unwrap(), "data");
    }

    #[test]
    fn only_the_complete_package_is_in_the_zip() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let package = root.join("Test.logicx");
        fs::create_dir_all(package.join("Media/Audio Files")).unwrap();
        fs::write(root.join("private.wav"), b"private").unwrap();
        fs::write(package.join("Media/Audio Files/input.wav"), b"audio").unwrap();
        assert!(archive(&root).is_err());
        fs::write(package.join("ProjectData"), b"data").unwrap();
        fs::write(root.join("._Test.logicx"), b"metadata").unwrap();
        let large = File::create(package.join("large")).unwrap();
        large.set_len(LIMIT).unwrap();
        assert!(archive(&root).unwrap_err().to_string().contains("8 GiB"));
        large.set_len(0).unwrap();
        let (name, file) = archive(&root).unwrap();
        assert_ne!(name, archive(&root).unwrap().0);
        let mut zip = zip::ZipArchive::new(file).unwrap();
        assert!(zip.file_names().all(|n| n.starts_with("Test.logicx/")));
        assert_eq!(zip.by_name("Test.logicx/Media/Audio Files/input.wav").unwrap().size(), 5);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 3);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("private.wav"), package.join("link")).unwrap();
            assert!(archive(&root).is_err());
        }
        fs::create_dir(root.join("Second.logicx")).unwrap();
        assert!(archive(&root).is_err());
    }
}
