//! Live collaboration's connection to the relay: JSON lines over TCP (prototype).
//!
//! The engine only sees a [`Link`]: a way to send a line and a queue of received ones. A reader
//! thread fills the queue and wakes the UI, whose next frame applies what arrived.

use crate::args::Collab;
use filmcraft_engine::Session;
use filmcraft_engine::collab::{Link, MediaDone, MediaJob, MediaLink};
use filmcraft_engine::relink::{FINGERPRINT_SPAN, fingerprint};
use std::io::{BufRead, BufReader, Read, Write};
use std::io::{Seek, SeekFrom};
use std::net::TcpStream;
use std::path::{Path, PathBuf};

/// A line longer than this is not a message of ours (the largest is a whole project).
const MAX_LINE: u64 = 256 << 20;

/// `cache` is where media files fetched from the room are kept on this machine.
pub fn start(session: &mut Session, collab: &Collab, ctx: &egui::Context, cache: PathBuf) -> Result<(), String> {
    let stream = TcpStream::connect(&collab.relay).map_err(|e| format!("{}: {e}", collab.relay))?;
    // small messages, sent as they come
    let _ = stream.set_nodelay(true);
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let (tx, recv) = std::sync::mpsc::channel();
    let wake = ctx.clone();
    std::thread::Builder::new()
        .name("collab-reader".into())
        .spawn(move || {
            loop {
                let mut line = String::new();
                match (&mut reader).take(MAX_LINE).read_line(&mut line) {
                    Ok(n) if n > 0 && line.ends_with('\n') => {
                        if tx.send(line).is_err() {
                            return;
                        }
                        wake.request_repaint();
                    }
                    // closed, failed or not ours: dropping `tx` tells the session
                    _ => {
                        wake.request_repaint();
                        return;
                    }
                }
            }
        })
        .map_err(|e| e.to_string())?;
    let mut out = stream;
    let send = move |mut line: String| {
        line.push('\n');
        out.write_all(line.as_bytes()).is_ok()
    };
    let name = collab.name.clone().or_else(|| std::env::var("USER").ok()).or_else(|| std::env::var("USERNAME").ok()).unwrap_or_else(|| "Someone".into());
    let key = std::env::var("FILMCRAFT_COLLAB_KEY").ok().filter(|k| !k.is_empty());
    // Media files travel on connections of their own, one at a time, off the UI thread.
    let (jobs, todo) = std::sync::mpsc::channel();
    let (finished, done) = std::sync::mpsc::channel();
    let transfers = Transfers { relay: collab.relay.clone(), key: key.clone(), cache };
    let wake = ctx.clone();
    std::thread::Builder::new()
        .name("collab-media".into())
        .spawn(move || {
            for job in todo {
                if finished.send(transfers.run(job)).is_err() {
                    return;
                }
                wake.request_repaint();
            }
        })
        .map_err(|e| e.to_string())?;
    let always_fetch = std::env::var("FILMCRAFT_COLLAB_MEDIA").is_ok_and(|v| v == "fetch");
    let media = Some(MediaLink { jobs, done, always_fetch });
    session.collab_start(Link { send: Box::new(send), recv, media }, &name, key, collab.host)
}

/// Media file transfers with the relay's store: each on a connection of its own.
struct Transfers {
    relay: String,
    key: Option<String>,
    cache: PathBuf,
}

impl Transfers {
    fn run(&self, job: MediaJob) -> MediaDone {
        let path = match &job {
            MediaJob::Upload { path, .. } | MediaJob::Download { path, .. } => path.clone(),
        };
        let done = match job {
            MediaJob::Upload { path, file } => self.upload(&file).map(|(key, size)| MediaDone::Uploaded { path, key, size }),
            MediaJob::Download { path, key, size } => self.download(&path, &key, size).map(|file| MediaDone::Downloaded { path, file }),
        };
        done.unwrap_or_else(|e| MediaDone::Failed { path, why: e.to_string() })
    }

    /// The store's answer line to a request.
    fn answer(reader: &mut BufReader<TcpStream>) -> std::io::Result<serde_json::Value> {
        let mut line = String::new();
        reader.take(4096).read_line(&mut line)?;
        let answer: serde_json::Value = serde_json::from_str(&line)?;
        match answer["ok"].as_bool() {
            Some(true) => Ok(answer),
            _ => Err(std::io::Error::other(answer["why"].as_str().unwrap_or("the relay refused").to_string())),
        }
    }

    /// Send `file` to the store; its key there and its size.
    fn upload(&self, file: &str) -> std::io::Result<(String, u64)> {
        let mut from = std::fs::File::open(file)?;
        let size = from.metadata()?.len();
        // the engine's media identity: the size and both ends of the file
        let mut end = |at: u64, len: u64| -> std::io::Result<Vec<u8>> {
            let mut part = Vec::new();
            from.seek(SeekFrom::Start(at))?;
            (&mut from).take(len).read_to_end(&mut part)?;
            Ok(part)
        };
        let span = FINGERPRINT_SPAN as u64;
        let head = end(0, span)?;
        let tail = if size > 2 * span { end(size - span, span)? } else { end(head.len() as u64, span)? };
        let key = format!("{size:x}-{:016x}", fingerprint(size, &head, &tail));
        from.seek(SeekFrom::Start(0))?;

        let mut out = TcpStream::connect(&self.relay)?;
        writeln!(out, "{}", serde_json::json!({"t": "put", "key": key, "size": size, "room": self.key}))?;
        std::io::copy(&mut from, &mut out)?;
        Self::answer(&mut BufReader::new(out))?;
        Ok((key, size))
    }

    /// Fetch the file kept under `key` into the cache; where it is.
    fn download(&self, path: &str, key: &str, size: u64) -> std::io::Result<String> {
        // The key and the path come from somebody else: neither may lead out of the cache.
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            return Err(std::io::Error::other("the room named the file by a key that is not one"));
        }
        // The file keeps its own name, in a folder of its own: media is named after its file, so
        // any other name here would rename it in the project everyone shares.
        let name: String =
            path.rsplit(['/', '\\']).next().unwrap_or_default().chars().map(|c| if c.is_control() || "<>:\"|?*".contains(c) { '_' } else { c }).collect();
        let name = if name.trim_matches('.').is_empty() { "media".to_string() } else { name };
        let folder = self.cache.join(key);
        std::fs::create_dir_all(&folder)?;
        let file = folder.join(name);
        let have = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.len() == size);
        if !have(&file) {
            let mut out = TcpStream::connect(&self.relay)?;
            writeln!(out, "{}", serde_json::json!({"t": "get", "key": key, "room": self.key}))?;
            let mut reader = BufReader::new(out);
            let there = Self::answer(&mut reader)?["size"].as_u64().unwrap_or(0);
            if there != size {
                // nothing is written: the store's word alone does not decide how much lands on this disk
                return Err(std::io::Error::other(format!("the store has {there} bytes under that key, not {size}")));
            }
            let part = self.cache.join(format!("{key}.part"));
            let got = std::io::copy(&mut reader.take(there), &mut std::fs::File::create(&part)?)?;
            if got != size {
                let _ = std::fs::remove_file(&part);
                return Err(std::io::Error::other(format!("{got} of {size} bytes arrived")));
            }
            std::fs::rename(&part, &file)?;
        }
        file.into_os_string().into_string().map_err(|_| std::io::Error::other("the cache folder's name is not text"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn a_download_takes_no_more_than_the_room_announced() {
        let relay = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = relay.local_addr().unwrap().to_string();
        // a store that says the file is far larger than announced, and sends that much
        let serving = std::thread::spawn(move || {
            let (mut stream, _) = relay.accept().unwrap();
            let mut asked = String::new();
            BufReader::new(stream.try_clone().unwrap()).read_line(&mut asked).unwrap();
            let _ = writeln!(stream, "{}", serde_json::json!({"ok": true, "size": 1 << 20}));
            let _ = stream.write_all(&vec![7u8; 1 << 20]);
        });
        let cache = std::env::temp_dir().join(format!("filmcraft-test-download-{}", std::process::id()));
        std::fs::create_dir_all(&cache).unwrap();
        let transfers = Transfers { relay: address, key: None, cache: cache.clone() };
        let answer = transfers.download("/far/away/voice.wav", "10-00", 16);
        serving.join().unwrap();
        assert!(answer.is_err(), "{answer:?}");
        let written: u64 = walk(&cache);
        assert_eq!(written, 0, "nothing of it is on this disk");
        std::fs::remove_dir_all(&cache).unwrap();
    }

    /// The bytes of every file under `dir`.
    fn walk(dir: &Path) -> u64 {
        std::fs::read_dir(dir).unwrap().flatten().map(|e| if e.path().is_dir() { walk(&e.path()) } else { e.metadata().unwrap().len() }).sum()
    }
}
