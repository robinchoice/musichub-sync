// The hub as the sync needs it. HttpHub talks to the Music Hub API; tests use an in-memory one.

use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;

use crate::layout::extension;
use crate::plan::Kind;
use crate::remote;

#[derive(Debug)]
pub enum Error {
    // The session is gone: log in again
    Unauthorized,
    Forbidden,
    UnconfirmedArchive,
    // E.g. a stem of an open track can't be replaced
    Conflict(String),
    // Storage or upload volume used up
    Full(String),
    Http(u16, String),
    Network(String),
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Unauthorized => write!(f, "Nicht mehr angemeldet"),
            Error::UnconfirmedArchive => write!(f, "ZIP-Registrierung nicht bestätigt"),
            Error::Forbidden => write!(f, "Keine Berechtigung"),
            Error::Conflict(m) | Error::Full(m) => write!(f, "{m}"),
            Error::Http(status, m) => write!(f, "Fehler {status}: {m}"),
            Error::Network(m) => write!(f, "Keine Verbindung: {m}"),
            Error::Io(e) => write!(f, "{e}"),
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub trait Hub {
    // Which hub this is, e.g. its URL; the index is bound to it
    fn origin(&self) -> String;
    // None when nothing changed since the last call
    fn state(&self) -> Result<Option<remote::State>>;
    // Transfers report the bytes moved so far to `progress`
    fn download(&self, kind: Kind, id: &str, to: &Path, progress: &dyn Fn(u64)) -> Result<()>;
    fn create_project(&self, name: &str) -> Result<String>;
    fn create_track(&self, project_id: &str, name: &str) -> Result<String>;
    fn upload_version(&self, track_id: &str, file: &Path, label: Option<&str>, parent_id: Option<&str>, sha256: &str, progress: &dyn Fn(u64)) -> Result<remote::Version>;
    fn upload_stem(&self, track_id: &str, file: &Path, name: &str, sha256: &str, progress: &dyn Fn(u64)) -> Result<remote::Stem>;
    fn replace_stem(&self, track_id: &str, stem_id: &str, file: &Path, sha256: &str, progress: &dyn Fn(u64)) -> Result<remote::Stem>;
    fn relabel(&self, version_id: &str, label: Option<&str>) -> Result<()>;
    fn trash(&self, kind: Kind, id: &str) -> Result<()>;
}

// Same as AUDIO_MIME_BY_EXTENSION in music-hub's shared package
pub fn mime_of(file_name: &str) -> &'static str {
    match extension(file_name).as_deref() {
        Some("mp3") => "audio/mpeg",
        Some("flac") => "audio/flac",
        Some("aiff" | "aif" | "aifc") => "audio/aiff",
        _ => "audio/wav",
    }
}

// Passes reads through and tells `progress` how many bytes went by so far
struct Counting<'a, R> {
    inner: R,
    done: u64,
    progress: &'a dyn Fn(u64),
}

impl<R: Read> Read for Counting<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.done += n as u64;
            (self.progress)(self.done);
        }
        Ok(n)
    }
}

fn counting<R: Read>(inner: R, progress: &dyn Fn(u64)) -> Counting<'_, R> {
    Counting { inner, done: 0, progress }
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

pub struct HttpHub {
    base: String,
    token: String,
    agent: ureq::Agent,
    etag: std::sync::Mutex<Option<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadUrl {
    upload_url: String,
    file_key: String,
}

#[derive(Deserialize)]
struct Url {
    url: String,
}

#[derive(Deserialize)]
struct Id {
    id: String,
}

impl HttpHub {
    pub fn new(server: &str, token: &str) -> Self {
        HttpHub {
            base: api_base(server),
            token: token.into(),
            agent: Self::transport().build(),
            etag: std::sync::Mutex::new(None),
        }
    }

    fn transport() -> ureq::AgentBuilder {
        // A server that connects and then stays silent, or stops taking an upload, must not hold a round forever;
        // the limits apply per read and write, so uploads and downloads may take as long as they need while bytes flow
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(15))
            .timeout_read(Duration::from_secs(60))
            .timeout_write(Duration::from_secs(60))
    }

    fn request(&self, method: &str, path: &str) -> ureq::Request {
        self.agent
            .request(method, &format!("{}{path}", self.base))
            .set("Authorization", &format!("Bearer {}", self.token))
            .set("User-Agent", concat!("MusicHubSync/", env!("CARGO_PKG_VERSION")))
    }

    fn send_json(&self, method: &str, path: &str, body: serde_json::Value) -> Result<ureq::Response> {
        checked(self.request(method, path).send_json(body))
    }

    fn get(&self, path: &str) -> Result<ureq::Response> {
        checked(self.request("GET", path).call())
    }

    pub fn share(&self, song: &crate::song::Song, name: &str, file: File) -> Result<()> {
        let size = file.metadata()?.len();
        if size > crate::snapshot::SINGLE_UPLOAD_LIMIT {
            if size > crate::snapshot::LIMIT {
                return Err(io::Error::other(crate::snapshot::TOO_LARGE).into());
            }
            if !name.ends_with(".logicx.zip") || name.encode_utf16().count() > 255 {
                return Err(io::Error::other("Ungültiger Logic-ZIP-Name / Invalid Logic ZIP name").into());
            }
            return self.share_large(song, name, size, file);
        }
        let path = format!("/files/project/{}", song.project_id);
        let mime = "application/zip";
        let upload: UploadUrl = parse(self.send_json("POST", &format!("{path}/upload-url"),
            json!({ "fileName": name, "fileSize": size, "mimeType": mime }))?)?;
        checked(self.agent.put(&upload.upload_url).set("Content-Type", mime)
            .set("Content-Length", &size.to_string()).send(file))?;
        self.send_json("POST", &path, json!({
            "originalFileName": name, "mimeType": mime, "fileKey": upload.file_key, "trackId": song.track_id,
        }))?;
        Ok(())
    }

    fn share_large(&self, song: &crate::song::Song, name: &str, size: u64, mut file: File) -> Result<()> {
        const PART: u64 = 32 * 1024 * 1024;
        let agent = Self::transport().redirects(0).https_only(self.base.starts_with("https://")).build();
        let request = |method: &str, path: &str| {
            agent.request(method, &format!("{}/files/archives{path}", self.base))
                .set("Authorization", &format!("Bearer {}", self.token))
                .set("User-Agent", concat!("MusicHubSync/", env!("CARGO_PKG_VERSION")))
        };
        let start = request("POST", "").send_json(json!({
            "projectId": song.project_id, "trackId": song.track_id, "fileName": name, "fileSize": size,
        }));
        let start = archive_response(start, 201)?;
        let id = start["id"].as_str().filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
            .ok_or_else(|| Error::Network("Invalid archive ID".into()))?;
        let result = (|| {
            let count = size.div_ceil(PART);
            if start["partSize"] != PART || start["partCount"] != count {
                return Err(Error::Network("Invalid archive part layout".into()));
            }
            for number in 1..=count {
                let offset = (number - 1) * PART;
                let length = PART.min(size - offset);
                let put = |file: &mut File| -> Result<_> {
                    let response = archive_response(request("POST", &format!("/{id}/parts/{number}")).call(), 200)?;
                    let url = response["uploadUrl"].as_str().ok_or_else(|| Error::Network("Missing upload URL".into()))?;
                    Ok(agent.put(url).set("Content-Length", &length.to_string()).send(file.take(length)))
                };
                let mut response = put(&mut file)?;
                if matches!(response, Err(ureq::Error::Status(403, _) | ureq::Error::Transport(_))) {
                    file.seek(SeekFrom::Start(offset))?;
                    response = put(&mut file)?;
                }
                if !matches!(response, Ok(r) if (200..300).contains(&r.status())) {
                    return Err(Error::Network(format!("Archive part {number} failed")));
                }
            }
            let complete = || archive_response(request("POST", &format!("/{id}/complete")).call(), 200);
            let confirmation = match complete() {
                Err(Error::Network(_) | Error::Http(500..=599, _)) => complete(),
                result => result,
            };
            match confirmation {
                Ok(body) if body["file"]["id"] == id => Ok(()),
                Ok(_) | Err(Error::Network(_) | Error::Http(500..=599, _)) => Err(Error::UnconfirmedArchive),
                Err(e) => Err(e),
            }
        })();
        if result.is_err() {
            let _ = request("DELETE", &format!("/{id}")).call();
        }
        result
    }

    // Straight to S3 with the presigned URL; size and type are part of the signature
    fn put_file(&self, upload: &UploadUrl, file: &Path, size: u64, progress: &dyn Fn(u64)) -> Result<()> {
        let response = self
            .agent
            .put(&upload.upload_url)
            .set("Content-Type", mime_of(&file_name(file)))
            .set("Content-Length", &size.to_string())
            .send(counting(File::open(file)?, progress));
        checked(response).map(|_| ())
    }

    // What's new in the user's projects, for the popover; passed on as the API sends it
    pub fn activity(&self, limit: u32) -> Result<serde_json::Value> {
        parse(self.get(&format!("/activity?limit={limit}"))?)
    }

    // Ends the session in the hub too, so a token left behind somewhere is worthless
    pub fn logout(&self) -> Result<()> {
        self.send_json("POST", "/auth/logout", json!({})).map(|_| ())
    }

    // Gets an upload URL from `path` and puts the file there; returns the body that registers it, and its size
    fn stage(&self, path: &str, file: &Path, sha256: &str, progress: &dyn Fn(u64)) -> Result<(serde_json::Value, u64)> {
        let name = file_name(file);
        let mime = mime_of(&name);
        let size = file.metadata()?.len();
        let upload: UploadUrl = parse(self.send_json("POST", path, json!({ "fileName": name, "mimeType": mime, "fileSize": size }))?)?;
        self.put_file(&upload, file, size, progress)?;
        Ok((json!({ "fileKey": upload.file_key, "originalFileName": name, "mimeType": mime, "sha256": sha256 }), size))
    }
}

// The hub's API under `server`
pub(crate) fn api_base(server: &str) -> String {
    format!("{}/api/v1", server.trim_end_matches('/'))
}

// The `error` the hub sends with a failed request, empty without one
pub(crate) fn error_message(response: ureq::Response) -> String {
    response.into_json::<serde_json::Value>().ok().and_then(|v| v.get("error").and_then(|e| e.as_str()).map(String::from)).unwrap_or_default()
}

fn archive_response(result: std::result::Result<ureq::Response, ureq::Error>, expected: u16) -> Result<serde_json::Value> {
    if let Err(ureq::Error::Status(429, _)) = result {
        return Err(Error::Http(429, String::new()));
    }
    let response = checked(result)?;
    if response.status() != expected {
        return Err(Error::Http(response.status(), "Unexpected archive response".into()));
    }
    parse(response)
}

fn checked(result: std::result::Result<ureq::Response, ureq::Error>) -> Result<ureq::Response> {
    match result {
        Ok(response) => Ok(response),
        Err(ureq::Error::Status(status, response)) => {
            let message = error_message(response);
            Err(match status {
                401 => Error::Unauthorized,
                403 => Error::Forbidden,
                409 => Error::Conflict(message),
                // A rate limit ends the round like a lost connection; the next round tries again
                429 => Error::Network("Der Hub bremst gerade, zu viele Anfragen".into()),
                413 | 507 => Error::Full(message),
                _ => Error::Http(status, message),
            })
        }
        Err(e) => Err(Error::Network(e.to_string())),
    }
}

pub(crate) fn parse<T: serde::de::DeserializeOwned>(response: ureq::Response) -> Result<T> {
    response.into_json().map_err(|e| Error::Network(e.to_string()))
}

fn field<T: serde::de::DeserializeOwned>(response: ureq::Response, key: &str) -> Result<T> {
    let mut value: serde_json::Value = parse(response)?;
    serde_json::from_value(value[key].take()).map_err(|e| Error::Network(e.to_string()))
}

impl Hub for HttpHub {
    fn origin(&self) -> String {
        self.base.clone()
    }

    fn state(&self) -> Result<Option<remote::State>> {
        let mut request = self.request("GET", "/sync/state");
        if let Some(etag) = self.etag.lock().unwrap().as_deref() {
            request = request.set("If-None-Match", etag);
        }
        let response = checked(request.call())?;
        if response.status() == 304 {
            return Ok(None);
        }
        let etag = response.header("ETag").map(String::from);
        let state = parse(response)?;
        *self.etag.lock().unwrap() = etag;
        Ok(Some(state))
    }

    fn download(&self, kind: Kind, id: &str, to: &Path, progress: &dyn Fn(u64)) -> Result<()> {
        let path = match kind {
            Kind::Version => format!("/versions/{id}/download-url"),
            Kind::Stem => format!("/stems/{id}/download-url"),
        };
        let url: Url = parse(self.get(&path)?)?;
        let response = checked(self.agent.get(&url.url).call())?;
        let mut body = counting(response.into_reader(), progress);
        let mut out = File::create(to)?;
        // A body that breaks off is a lost connection that ends the round, not a problem of this one file
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = match body.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(Error::Network(e.to_string())),
            };
            out.write_all(&buf[..n])?;
        }
        out.sync_all()?;
        Ok(())
    }

    fn create_project(&self, name: &str) -> Result<String> {
        let project: Id = field(self.send_json("POST", "/projects", json!({ "name": name }))?, "project")?;
        Ok(project.id)
    }

    fn create_track(&self, project_id: &str, name: &str) -> Result<String> {
        let track: Id = field(self.send_json("POST", &format!("/tracks/{project_id}"), json!({ "name": name }))?, "track")?;
        Ok(track.id)
    }

    fn upload_version(&self, track_id: &str, file: &Path, label: Option<&str>, parent_id: Option<&str>, sha256: &str, progress: &dyn Fn(u64)) -> Result<remote::Version> {
        let (mut body, size) = self.stage(&format!("/versions/track/{track_id}/upload-url"), file, sha256, progress)?;
        body["fileSize"] = json!(size);
        if let Some(label) = label {
            body["label"] = json!(label);
        }
        if let Some(parent) = parent_id {
            body["parentVersionId"] = json!(parent);
        }
        field(self.send_json("POST", &format!("/versions/track/{track_id}"), body)?, "version")
    }

    fn upload_stem(&self, track_id: &str, file: &Path, name: &str, sha256: &str, progress: &dyn Fn(u64)) -> Result<remote::Stem> {
        let (mut body, size) = self.stage(&format!("/stems/track/{track_id}/upload-url"), file, sha256, progress)?;
        body["name"] = json!(name);
        body["fileSize"] = json!(size);
        field(self.send_json("POST", &format!("/stems/track/{track_id}"), body)?, "stem")
    }

    fn replace_stem(&self, track_id: &str, stem_id: &str, file: &Path, sha256: &str, progress: &dyn Fn(u64)) -> Result<remote::Stem> {
        let (body, _) = self.stage(&format!("/stems/track/{track_id}/upload-url"), file, sha256, progress)?;
        field(self.send_json("POST", &format!("/stems/{stem_id}/replace"), body)?, "stem")
    }

    fn relabel(&self, version_id: &str, label: Option<&str>) -> Result<()> {
        self.send_json("PATCH", &format!("/versions/{version_id}"), json!({ "label": label })).map(|_| ())
    }

    fn trash(&self, kind: Kind, id: &str) -> Result<()> {
        let path = match kind {
            Kind::Version => format!("/versions/{id}"),
            Kind::Stem => format!("/stems/{id}"),
        };
        checked(self.request("DELETE", &path).call()).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_uses_project_files_and_registers_the_selected_track() {
        use std::io::{BufRead, BufReader, Seek};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let upload = json!({"uploadUrl": format!("{server}/object"), "fileKey": "key"}).to_string();
        let worker = std::thread::spawn(move || {
            for (route, response) in [
                ("POST /api/v1/files/project/p/upload-url", upload.as_str()),
                ("PUT /object", ""),
                ("POST /api/v1/files/project/p", "{}"),
            ] {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                let mut lines = reader.by_ref().lines().map(|line| line.unwrap());
                assert!(lines.next().unwrap().starts_with(&format!("{route} HTTP")));
                let headers = lines.take_while(|line| !line.is_empty()).collect::<Vec<_>>().join("\n").to_lowercase();
                let size = headers.lines().find_map(|line| line.strip_prefix("content-length: ")).unwrap().parse().unwrap();
                let mut body = vec![0; size];
                reader.read_exact(&mut body).unwrap();
                if route.starts_with("PUT") {
                    assert!(headers.contains("content-type: application/zip") && !headers.contains("authorization:"));
                    assert_eq!(body, b"zip");
                } else {
                    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(json["mimeType"], "application/zip");
                    if route.ends_with("upload-url") {
                        assert_eq!(json["fileSize"], 3);
                    } else {
                        assert_eq!(json["trackId"], "t");
                        assert_eq!(json["fileKey"], "key");
                        assert_eq!(json["originalFileName"], "test.zip");
                    }
                }
                write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
            }
        });
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"zip").unwrap();
        file.rewind().unwrap();
        let song = crate::song::Song { folder: "song".into(), project_id: "p".into(), track_id: "t".into(), ..Default::default() };
        HttpHub::new(&server, "token").share(&song, "test.zip", file).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn regression_a_rate_limit_ends_the_round_instead_of_failing_every_file() {
        let response = ureq::Response::new(429, "Too Many Requests", "").unwrap();
        assert!(matches!(checked(Err(ureq::Error::Status(429, response))), Err(Error::Network(_))));
    }

    #[test]
    fn regression_a_connection_lost_mid_download_ends_the_round() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let url = format!(r#"{{"url":"{server}/file"}}"#);
        std::thread::spawn(move || {
            let answers = [
                format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{url}", url.len()),
                "HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nConnection: close\r\n\r\nonly a part".to_string(),
            ];
            for answer in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = stream.read(&mut [0u8; 4096]);
                stream.write_all(answer.as_bytes()).unwrap();
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let result = HttpHub::new(&server, "token").download(Kind::Version, "v1", &dir.path().join("v1.wav"), &|_| {});
        assert!(matches!(result, Err(Error::Network(_))), "{result:?}");
    }
}
