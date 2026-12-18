use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::TcpListener;
use std::thread;

use musichub_sync_core::{
    hub::{Error, HttpHub},
    song::Song,
};
use serde_json::{json, Value};

const MIB: u64 = 1024 * 1024;
const PART: u64 = 32 * MIB;
const NAME: &str = "song.logicx.zip";
const ID: &str = "6ee9e480-e36e-4be4-9f14-25e2775b03e4";

fn share(base: &str, name: &str, size: u64) -> Result<(), Error> {
    let mut file = tempfile::tempfile().unwrap();
    file.set_len(size).unwrap();
    file.seek(SeekFrom::End(-1)).unwrap();
    file.write_all(&[42]).unwrap();
    file.rewind().unwrap();
    send(base, name, file)
}

fn send(base: &str, name: &str, file: std::fs::File) -> Result<(), Error> {
    let song = Song {
        project_id: "p".into(),
        track_id: "t".into(),
        ..Default::default()
    };
    HttpHub::new(base, "token").share(&song, name, file)
}

struct Server(TcpListener);

impl Server {
    fn new() -> Self {
        Self(TcpListener::bind("127.0.0.1:0").unwrap())
    }

    fn url(&self) -> String {
        format!("http://{}", self.0.local_addr().unwrap())
    }

    fn request(&self, route: &str, status: u16, body: Value) -> Value {
        let (stream, _) = self.0.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let mut lines = reader.by_ref().lines().map(Result::unwrap);
        let line = lines.next().unwrap();
        let headers = lines.take_while(|line| !line.is_empty()).collect::<Vec<_>>().join("\n").to_lowercase();
        let length = headers.lines().find_map(|line| line.strip_prefix("content-length: "));
        let len: u64 = length.unwrap_or("0").parse().unwrap();
        assert!(!headers.contains("transfer-encoding:"));
        let received = if route == "put" {
            assert!(line.starts_with("PUT /object?signature=test HTTP"));
            assert!(!headers.contains("authorization:"));
            assert!(len > 0 && len <= PART);
            let count = io::copy(&mut reader.by_ref().take(len - 1), &mut io::sink()).unwrap();
            assert_eq!(count, len - 1);
            let mut last = [0];
            reader.read_exact(&mut last).unwrap();
            json!([len, last[0]])
        } else {
            let method = if route == format!("archives/{ID}") { "DELETE" } else { "POST" };
            assert!(line.starts_with(&format!("{method} /api/v1/files/{route} HTTP")), "{line}");
            assert!(headers.contains("authorization: bearer token"));
            if route.starts_with("archives/") {
                assert_eq!(len, 0);
                Value::Null
            } else {
                serde_json::from_reader(reader.by_ref().take(len)).unwrap()
            }
        };
        let response = body.to_string();
        write!(
            reader.get_mut(),
            "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
            response.len()
        )
        .unwrap();
        received
    }

    fn start(&self, size: u64) {
        let reply = json!({"id":ID, "partSize":PART, "partCount":size.div_ceil(PART)});
        assert_eq!(
            self.request("archives", 201, reply),
            json!({"projectId":"p", "trackId":"t", "fileName": NAME, "fileSize": size})
        );
    }

    fn part(&self, number: u64, status: u16) -> Value {
        self.request(
            &format!("archives/{ID}/parts/{number}"),
            200,
            json!({"uploadUrl": format!("{}/object?signature=test", self.url())}),
        );
        self.request("put", status, Value::Null)
    }

    fn abort(&self) {
        self.request(&format!("archives/{ID}"), 200, json!({"ok":true}));
    }
}

#[test]
fn size_and_suffix_gate_only_the_large_upload() {
    for (name, size) in [
        ("audio.wav", 501 * MIB),
        ("test.zip", 501 * MIB),
        (&format!("{}.logicx.zip", "a".repeat(245)), 501 * MIB),
        (NAME, 8192 * MIB + 1),
    ] {
        assert!(matches!(share("", name, size), Err(Error::Io(_))));
    }
    for (size, route) in [(500 * MIB, "project/p/upload-url"), (8192 * MIB, "archives")] {
        let server = Server::new();
        let url = server.url();
        let worker = thread::spawn(move || server.request(route, 403, Value::Null));
        assert!(matches!(share(&url, NAME, size), Err(Error::Forbidden)));
        assert_eq!(worker.join().unwrap()["fileSize"], size);
    }
}

fn multipart(size: u64, confirmed: bool) {
    let server = Server::new();
    let url = server.url();
    let worker = thread::spawn(move || {
        server.start(size);
        for number in 1..=size.div_ceil(PART) {
            let left = size - (number - 1) * PART;
            let expected = json!([left.min(PART), if left <= PART { 42 } else { 0 }]);
            if left < PART {
                assert_eq!(server.part(number, 403), expected);
            }
            assert_eq!(server.part(number, 200), expected);
        }
        let route = format!("archives/{ID}/complete");
        if confirmed {
            server.request(&route, 503, Value::Null);
            server.request(&route, 200, json!({"file":{"id":ID}}));
        } else {
            server.request(&route, 200, json!({}));
            server.abort();
        }
    });
    let result = share(&url, NAME, size);
    if confirmed {
        result.unwrap();
    } else {
        assert!(matches!(result, Err(Error::UnconfirmedArchive)));
    }
    worker.join().unwrap();
}

#[test]
fn streams_in_order_refreshes_expired_url_and_retries_completion() {
    multipart(500 * MIB + 1, true);
}

#[test]
#[ignore = "streams 7 GiB over loopback"]
fn seven_gib_exact_parts() {
    multipart(7 * 1024 * MIB, true);
}

#[test]
fn requires_a_registered_file() {
    multipart(501 * MIB, false);
}

#[test]
fn failed_put_releases_the_file_and_aborts() {
    let archive = tempfile::NamedTempFile::new().unwrap();
    archive.as_file().set_len(501 * MIB).unwrap();
    let file = archive.reopen().unwrap();
    file.try_lock().unwrap();
    let server = Server::new();
    let url = server.url();
    let worker = thread::spawn(move || {
        server.start(501 * MIB);
        server.part(1, 302);
        server.abort();
    });
    assert!(matches!(send(&url, NAME, file), Err(Error::Network(_))));
    archive.as_file().try_lock().unwrap();
    worker.join().unwrap();
}

#[test]
fn refused_part_preserves_the_permission_error_even_if_abort_fails() {
    let server = Server::new();
    let url = server.url();
    let worker = thread::spawn(move || {
        server.start(501 * MIB);
        server.request(&format!("archives/{ID}/parts/1"), 403, Value::Null);
        server.request(&format!("archives/{ID}"), 500, Value::Null);
    });
    assert!(matches!(share(&url, NAME, 501 * MIB), Err(Error::Forbidden)));
    worker.join().unwrap();
}

#[test]
fn daily_limit_and_storage_full_are_distinct() {
    for status in [413, 429] {
        let server = Server::new();
        let url = server.url();
        let worker = thread::spawn(move || server.request("archives", status, Value::Null));
        let error = share(&url, NAME, 501 * MIB).unwrap_err();
        assert!(matches!(
            (status, error),
            (413, Error::Full(_)) | (429, Error::Http(429, _))
        ));
        worker.join().unwrap();
    }
}
