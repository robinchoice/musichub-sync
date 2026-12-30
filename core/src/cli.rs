use std::fs;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(windows)]
use uds_windows::{UnixListener, UnixStream};

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize)]
pub enum Command {
    Status,
    Sync,
    Pause,
    Resume,
    Project { id: String, sync: bool },
    Songs(SongCommand),
}

#[derive(Serialize, Deserialize)]
pub enum SongCommand {
    List,
    Folder { project_id: String, track_id: String, folder: PathBuf, action: SongAction },
}

#[derive(Serialize, Deserialize)]
pub enum SongAction {
    Preview,
    Link(String),
    ApproveLocal(String),
}

pub type Reply = Result<Value, String>;

pub fn directory() -> io::Result<PathBuf> {
    std::env::home_dir()
        .filter(|home| home.is_absolute())
        .map(|home| home.join(".musichub-sync"))
        .ok_or_else(|| io::Error::other("Home-Verzeichnis fehlt / Missing home directory"))
}

fn socket(dir: &Path) -> io::Result<PathBuf> {
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir() {
        return Err(io::Error::other("Invalid CLI directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.mode() & 0o077 != 0 || meta.uid() != dir.parent().unwrap().metadata()?.uid() {
            return Err(io::Error::other("CLI directory must be private"));
        }
    }
    Ok(dir.join("control.sock"))
}

pub fn listen(dir: &Path) -> io::Result<UnixListener> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.recursive(true).create(dir)?;
    let path = socket(dir)?;
    if let Ok(meta) = path.symlink_metadata() {
        #[cfg(unix)]
        let stale = std::os::unix::fs::FileTypeExt::is_socket(&meta.file_type());
        #[cfg(windows)]
        let stale = std::os::windows::fs::MetadataExt::file_attributes(&meta) & 0x400 != 0;
        if stale && UnixStream::connect(&path).is_err() {
            fs::remove_file(&path)?;
        }
    }
    UnixListener::bind(path)
}

fn timeouts(stream: &UnixStream) -> io::Result<()> {
    let timeout = Some(Duration::from_secs(5));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)
}

pub fn serve(mut stream: UnixStream, handle: impl FnOnce(Command) -> Reply) -> io::Result<()> {
    timeouts(&stream)?;
    let mut input = Vec::new();
    (&stream).take(4097).read_to_end(&mut input)?;
    if input.len() > 4096 {
        return Err(io::Error::other("CLI request too large"));
    }
    let reply = handle(serde_json::from_slice(&input)?);
    stream.write_all(&serde_json::to_vec(&reply)?)
}

pub fn serve_connections(
    connections: impl Iterator<Item = io::Result<UnixStream>>,
    handle: impl Fn(Command) -> Reply + Sync,
) -> io::Result<()> {
    std::thread::scope(|scope| {
        for connection in connections {
            let stream = connection?;
            scope.spawn(|| { let _ = serve(stream, &handle); });
        }
        Ok(())
    })
}

pub fn request(command: Command) -> io::Result<Reply> {
    let mut stream = UnixStream::connect(socket(&directory()?)?)?;
    timeouts(&stream)?;
    if matches!(command, Command::Songs(_)) {
        // Hashing a whole song and checking missing hub hashes can take minutes.
        stream.set_read_timeout(Some(Duration::from_secs(900)))?;
    }
    stream.write_all(&serde_json::to_vec(&command)?)?;
    stream.shutdown(Shutdown::Write)?;
    let mut reply = Vec::new();
    stream.take(16 * 1024 * 1024).read_to_end(&mut reply)?;
    Ok(serde_json::from_slice(&reply)?)
}
