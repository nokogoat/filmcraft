//! Live collaboration's connection to the relay: JSON lines over TCP (prototype).
//!
//! The engine only sees a [`Link`]: a way to send a line and a queue of received ones. A reader
//! thread fills the queue and wakes the UI, whose next frame applies what arrived.

use crate::args::Collab;
use filmcraft_engine::Session;
use filmcraft_engine::collab::{Link, LinkEvent, MediaDone, MediaJob, MediaLink};
use filmcraft_engine::relink::{FINGERPRINT_SPAN, fingerprint};
use std::io::{BufRead, BufReader, Read, Write};
use std::io::{Seek, SeekFrom};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::time::{Duration, Instant};

/// A line longer than this is not a message of ours (the largest is a whole project).
const MAX_LINE: u64 = 256 << 20;

/// How a connection is watched.
#[derive(Clone, Copy)]
struct Pace {
    /// How often a line goes to the room only to be answered.
    ping: Duration,
    /// How long the room may say nothing (it answers every ping) before the connection counts as lost.
    silent: Duration,
}

const PACE: Pace = Pace { ping: Duration::from_secs(2), silent: Duration::from_secs(8) };
/// The size past which the room's log starts over instead of growing.
const ROOM_LOG_STARTS_OVER: u64 = 4 << 20;

/// How long a lost connection is tried again before collaboration stops.
const GIVE_UP: Duration = Duration::from_secs(120);
/// The wait before the first try and the longest one between two tries: each try doubles it.
const RETRY_FIRST: Duration = Duration::from_millis(500);
const RETRY_LAST: Duration = Duration::from_secs(5);
/// A connection that lasted this long was one: the next time it is lost, the count starts over.
const LASTED: Duration = Duration::from_secs(10);

/// The room this program opened for the project it shares. Should it be gone when the connection is
/// lost, it is opened again, and it starts from the document this program has.
struct OwnRoom {
    /// The address the others were given.
    relay: String,
    key: Option<String>,
    cache: PathBuf,
}

/// `cache` is where media files fetched from the room are kept on this machine.
pub fn start(session: &mut Session, collab: &Collab, ctx: &egui::Context, cache: PathBuf) -> Result<(), String> {
    start_with(session, collab, ctx, cache, None)
}

fn start_with(session: &mut Session, collab: &Collab, ctx: &egui::Context, cache: PathBuf, own: Option<OwnRoom>) -> Result<(), String> {
    let stream = TcpStream::connect(&collab.relay).map_err(|e| format!("{}: {e}", collab.relay))?;
    let (events, recv) = std::sync::mpsc::channel();
    let (lines, outgoing) = std::sync::mpsc::channel();
    let (relay, wake) = (collab.relay.clone(), ctx.clone());
    std::thread::Builder::new()
        .name("collab-link".into())
        .spawn(move || keep_connected(stream, &relay, own.as_ref(), &events, &outgoing, &wake, PACE))
        .map_err(|e| e.to_string())?;
    // `false` once the thread above has given the connection up
    let send = move |line: String| lines.send(line).is_ok();
    let name = collab.name.clone().or_else(|| std::env::var("USER").ok()).or_else(|| std::env::var("USERNAME").ok()).unwrap_or_else(|| "Someone".into());
    let key = collab.key.clone().or_else(|| std::env::var("FILMCRAFT_COLLAB_KEY").ok()).filter(|k| !k.is_empty());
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

/// What comes from the room, stamped: `heard` is when the last byte arrived, in milliseconds since `since`.
struct Stamped {
    from: TcpStream,
    since: Instant,
    heard: Arc<AtomicU64>,
}

impl Read for Stamped {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.from.read(buf)?;
        if n > 0 {
            self.heard.store(u64::try_from(self.since.elapsed().as_millis()).unwrap_or(u64::MAX), Ordering::Relaxed);
        }
        Ok(n)
    }
}

/// Pass the room's lines on until the connection ends. The answers to pings stop here.
fn read_lines(from: Stamped, events: &Sender<LinkEvent>, wake: &egui::Context) {
    let pong = filmcraft_engine::collab::pong_line();
    let mut reader = BufReader::new(from);
    loop {
        let mut line = String::new();
        match (&mut reader).take(MAX_LINE).read_line(&mut line) {
            Ok(n) if n > 0 && line.ends_with('\n') => {
                if line.trim_end() == pong {
                    continue;
                }
                if events.send(LinkEvent::Line(line)).is_err() {
                    return;
                }
                wake.request_repaint();
            }
            // closed, failed or not ours
            _ => return,
        }
    }
}

/// One connection to the room at a time, for as long as the session wants one. Lines to send come
/// from `outgoing`; the room's lines and what becomes of the connection go to `events`, in the order
/// it happens. A connection is lost when it closes, when a write fails or when the room has said
/// nothing for `pace.silent`; another is tried for [`GIVE_UP`], then `events` is dropped: collaboration stops.
fn keep_connected(
    mut stream: TcpStream,
    relay: &str,
    own: Option<&OwnRoom>,
    events: &Sender<LinkEvent>,
    outgoing: &Receiver<String>,
    wake: &egui::Context,
    pace: Pace,
) {
    let ping = filmcraft_engine::collab::ping_line();
    // the first connection opens with the session's `Hello`, like each one after it
    let mut greeted = false;
    // Since when there has been no connection that lasted, and how long to wait before the next try. A connection
    // that is made and lost at once (a network that accepts and then drops) counts as none.
    let (mut lost, mut wait): (Option<Instant>, Duration) = (None, RETRY_FIRST);
    loop {
        // small messages, sent as they come
        let _ = stream.set_nodelay(true);
        let _ = stream.set_write_timeout(Some(pace.silent));
        let (since, heard) = (Instant::now(), Arc::new(AtomicU64::new(0)));
        let reader = stream.try_clone().ok().and_then(|from| {
            let (from, events, wake) = (Stamped { from, since, heard: heard.clone() }, events.clone(), wake.clone());
            std::thread::Builder::new().name("collab-reader".into()).spawn(move || read_lines(from, &events, &wake)).ok()
        });
        // The room answers a ping and nothing else for sure: what this person sends is passed on to the others, not
        // back. So a ping goes out on time whatever else is sent, or whoever keeps sending (a pointer that moves)
        // while the others are idle would hear nothing and take a good connection for a lost one.
        let mut pinged = Instant::now();
        let let_go = loop {
            let silent = since.elapsed().saturating_sub(Duration::from_millis(heard.load(Ordering::Relaxed)));
            if reader.as_ref().is_none_or(std::thread::JoinHandle::is_finished) || silent > pace.silent {
                break false;
            }
            match outgoing.recv_timeout(pace.ping.min(Duration::from_millis(200))) {
                // A line written before the session knew of the new connection belongs to the old one: the session
                // says again what matters, after its `Hello`.
                Ok(line) if !greeted && !filmcraft_engine::collab::is_hello(&line) => {}
                Ok(mut line) => {
                    greeted = true;
                    line.push('\n');
                    if stream.write_all(line.as_bytes()).is_err() {
                        break false;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break true,
            }
            if greeted && pinged.elapsed() >= pace.ping {
                if stream.write_all(format!("{ping}\n").as_bytes()).is_err() {
                    break false;
                }
                pinged = Instant::now();
            }
        };
        let _ = stream.shutdown(std::net::Shutdown::Both);
        // every line of this connection is passed on before the session hears it is lost
        if let Some(reader) = reader {
            let _ = reader.join();
        }
        if let_go || events.send(LinkEvent::Down).is_err() {
            return;
        }
        wake.request_repaint();
        log::warn!("collaboration: the connection to the room at {relay} is lost; trying again");
        if since.elapsed() > LASTED {
            (lost, wait) = (None, RETRY_FIRST);
        }
        let lost = *lost.get_or_insert_with(Instant::now);
        stream = loop {
            std::thread::sleep(wait);
            wait = (wait * 2).min(RETRY_LAST);
            loop {
                match outgoing.try_recv() {
                    Ok(_) => {}
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
            if lost.elapsed() > GIVE_UP {
                log::warn!("collaboration: no connection to the room at {relay} after {} s: giving up", GIVE_UP.as_secs());
                wake.request_repaint();
                return;
            }
            if let Some(found) = dial(relay) {
                break found;
            }
            // the room this program opened is gone: open it again
            if let Some(own) = own
                && let Ok(mut room) = open_room(&own.relay, own.key.as_deref(), &own.cache, true)
            {
                log::info!("collaboration: the room at {} was gone and is opened again", own.relay);
                let _ = std::thread::Builder::new().name("collab-room".into()).spawn(move || drop(room.wait()));
                wait = Duration::from_millis(100);
            }
        };
        greeted = false;
        log::info!("collaboration: connected to the room at {relay} again");
        if events.send(LinkEvent::Up).is_err() {
            return;
        }
        wake.request_repaint();
    }
}

/// A connection to `relay`, when it answers soon.
fn dial(relay: &str) -> Option<TcpStream> {
    use std::net::ToSocketAddrs;
    relay.to_socket_addrs().ok()?.find_map(|address| TcpStream::connect_timeout(&address, ROOM_ANSWERS_IN).ok())
}

/// What File ▸ Share Project… and File ▸ Join a Project… need from the program: this computer's
/// address, a new room key, and the connection itself. `cache` as for [`start`].
pub fn host(cache: PathBuf) -> filmcraft_ui_egui::CollabHost {
    filmcraft_ui_egui::CollabHost {
        local_room: Box::new(|| format!("{}:{}", local_address(), filmcraft_engine::collab::invite::DEFAULT_PORT)),
        new_key: Box::new(new_key),
        connect: Box::new(move |session, ctx, request| connect(session, ctx, request, cache.clone())),
    }
}

fn connect(session: &mut Session, ctx: &egui::Context, request: &filmcraft_ui_egui::CollabRequest, cache: PathBuf) -> Result<(), String> {
    let name = Some(request.name.trim().to_string()).filter(|name| !name.is_empty());
    // Sharing at an address where no room answers yet opens the room, when the address is this computer's.
    let opened = if request.host && !answers(&request.relay) { Some(open_room(&request.relay, request.key.as_deref(), &cache, false)?) } else { None };
    // A room opened here is talked to here: whatever becomes of the network the others come by, this
    // program keeps its room. The others are still given the address that was typed.
    let (relay, own) = match (&opened, request.relay.rsplit_once(':')) {
        (Some(_), Some((_, port))) => {
            (format!("127.0.0.1:{port}"), Some(OwnRoom { relay: request.relay.clone(), key: request.key.clone(), cache: cache.clone() }))
        }
        _ => (request.relay.clone(), None),
    };
    let collab = Collab { relay, host: request.host, name, key: request.key.clone() };
    match (start_with(session, &collab, ctx, cache, own), opened) {
        (Ok(()), Some(mut room)) => {
            // The room goes on while people are in it, and ends by itself (`--once`): the others
            // keep working if this program closes first. Waiting for it here only reaps it.
            let _ = std::thread::Builder::new().name("collab-room".into()).spawn(move || drop(room.wait()));
            Ok(())
        }
        (Ok(()), None) => Ok(()),
        (Err(why), opened) => {
            if let Some(mut room) = opened {
                let _ = room.kill();
                let _ = room.wait();
            }
            Err(why)
        }
    }
}

/// How long a room gets to answer.
const ROOM_ANSWERS_IN: std::time::Duration = std::time::Duration::from_millis(1500);

/// Something listens at `relay`.
fn answers(relay: &str) -> bool {
    use std::net::ToSocketAddrs;
    relay.to_socket_addrs().is_ok_and(|mut found| found.any(|address| TcpStream::connect_timeout(&address, ROOM_ANSWERS_IN).is_ok()))
}

/// `host` names this computer: a room there is one this program can open.
fn is_this_computer(host: &str) -> bool {
    match host.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>() {
        // an address is this computer's when a socket can be bound to it
        Ok(ip) => ip.is_loopback() || std::net::UdpSocket::bind((ip, 0)).is_ok(),
        Err(_) => host == "localhost",
    }
}

/// Start `filmcraft-relay` (the program beside this one) for the room at `relay`, and wait until it listens.
/// `again`: it is the room that was there, which goes on from what it wrote down, not a new one.
fn open_room(relay: &str, key: Option<&str>, cache: &std::path::Path, again: bool) -> Result<std::process::Child, String> {
    let (host, port) = relay.rsplit_once(':').ok_or("a room's address ends with a port, like :9900")?;
    if !is_this_computer(host) {
        return Err(format!(
            "No room answers at {relay}. Start filmcraft-relay on that computer first, or give this computer's own address to open the room here."
        ));
    }
    let loopback = host == "localhost" || host.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if !loopback && key.is_none_or(str::is_empty) {
        return Err("A room other computers can reach needs a key.".into());
    }
    let program = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(format!("filmcraft-relay{}", std::env::consts::EXE_SUFFIX))))
        .filter(|program| program.is_file())
        .ok_or("filmcraft-relay is not beside this program: the room cannot be opened from here.")?;
    let mut command = std::process::Command::new(program);
    // every address of this computer: the one typed is the one the others are given
    command.args(["--port", port, "--bind", if loopback { "127.0.0.1" } else { "0.0.0.0" }, "--once"]);
    if let Some(data) = cache.parent() {
        let journal = data.join(format!("collab-room-{port}.journal"));
        if !again {
            let _ = std::fs::remove_file(&journal);
        }
        command.arg("--journal").arg(journal);
    }
    // What the room says (who joins, each change it orders, each one it refuses and why) is kept beside this
    // program's own log, for when two people did not see the same thing. A room opened again writes after the one
    // before it, whose last lines say how it ended. A room that cannot write there says nothing.
    let said = cache.parent().map(|data| data.join("Logs")).filter(|logs| logs.is_dir()).and_then(|logs| {
        let log = logs.join("collab-room.log");
        // not without end: a log that has grown large starts over
        let append = std::fs::metadata(&log).is_ok_and(|meta| meta.len() < ROOM_LOG_STARTS_OVER);
        std::fs::OpenOptions::new().create(true).write(true).append(append).truncate(!append).open(log).ok()
    });
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(said.map_or_else(std::process::Stdio::null, std::process::Stdio::from));
    match key {
        Some(key) => command.env("FILMCRAFT_COLLAB_KEY", key),
        None => command.env_remove("FILMCRAFT_COLLAB_KEY"),
    };
    let mut room = command.spawn().map_err(|e| format!("filmcraft-relay could not start: {e}"))?;
    let local = format!("127.0.0.1:{port}");
    for _ in 0..60 {
        if answers(&local) {
            return Ok(room);
        }
        if room.try_wait().ok().flatten().is_some() {
            return Err(format!("The room could not open on port {port}: something else may be using it."));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let _ = room.kill();
    let _ = room.wait();
    Err(format!("The room did not open on port {port}."))
}

/// The address the others on the network reach this computer at, as far as it can be told: the
/// one its traffic leaves from. Nothing is sent to find it.
fn local_address() -> String {
    let found = std::net::UdpSocket::bind(("0.0.0.0", 0)).and_then(|socket| {
        // 192.0.2.1 is a documentation address: connecting a UDP socket only picks the route
        socket.connect(("192.0.2.1", 9))?;
        socket.local_addr()
    });
    found.ok().map(|address| address.ip()).filter(|ip| !ip.is_unspecified()).map_or_else(|| "127.0.0.1".to_string(), |ip| ip.to_string())
}

/// A room key nobody could guess: 128 bits from the system.
fn new_key() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut bytes = [0u8; 16];
    #[cfg(unix)]
    let filled = std::fs::File::open("/dev/urandom").and_then(|mut source| source.read_exact(&mut bytes)).is_ok();
    #[cfg(not(unix))]
    let filled = false;
    if !filled {
        // the standard library seeds every `RandomState` from the system's random source
        for chunk in bytes.chunks_mut(8) {
            let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
            hasher.write_u32(std::process::id());
            chunk.copy_from_slice(&hasher.finish().to_le_bytes()[..chunk.len()]);
        }
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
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

    #[test]
    fn a_connection_that_keeps_sending_is_not_taken_for_a_lost_one() {
        // a room where the others are idle: it answers pings and has nothing else to say
        let room = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = room.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = room.accept() else { return };
            let (ping, pong) = (filmcraft_engine::collab::ping_line(), filmcraft_engine::collab::pong_line());
            for line in BufReader::new(stream.try_clone().unwrap()).lines().map_while(Result::ok) {
                if line == ping && writeln!(stream, "{pong}").is_err() {
                    return;
                }
            }
        });
        let stream = TcpStream::connect(&address).unwrap();
        let (events, heard) = std::sync::mpsc::channel();
        let (lines, outgoing) = std::sync::mpsc::channel();
        let pace = Pace { ping: Duration::from_millis(20), silent: Duration::from_millis(300) };
        let link = std::thread::spawn(move || keep_connected(stream, &address, None, &events, &outgoing, &egui::Context::default(), pace));
        lines.send(serde_json::json!({"t": "hello", "name": "A", "version": "v"}).to_string()).unwrap();
        // someone who moves the pointer says where it is many times a second, for longer than the silence that
        // means a lost connection
        let until = Instant::now() + pace.silent * 4;
        while Instant::now() < until {
            lines.send(serde_json::json!({"t": "presence", "state": {}}).to_string()).unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(lines);
        link.join().unwrap();
        assert!(!heard.try_iter().any(|e| matches!(e, LinkEvent::Down)), "the connection was good all along");
    }

    #[test]
    fn a_room_is_opened_only_on_this_computer() {
        assert!(is_this_computer("127.0.0.1") && is_this_computer("localhost") && is_this_computer("[::1]"));
        // a documentation address, and a name that is someone else's
        assert!(!is_this_computer("192.0.2.1") && !is_this_computer("example.org"));
        // both are refused before a room starts: nothing is written
        let nowhere = std::env::temp_dir().join("collab-media");
        let refused = open_room("192.0.2.1:9900", Some("k"), &nowhere, false).map(|_| ()).unwrap_err();
        assert!(refused.contains("192.0.2.1:9900"), "{refused}");
        let local = local_address();
        assert!(is_this_computer(&local), "{local} is where the others reach this computer");
        assert!(open_room(&format!("{local}:9900"), None, &nowhere, false).is_err() || local == "127.0.0.1", "a room others can reach needs a key");
    }

    #[test]
    fn room_keys_differ_and_fit_an_invitation() {
        let (one, other) = (new_key(), new_key());
        assert!(one != other && one.len() == 32 && one.bytes().all(|b| b.is_ascii_hexdigit()), "{one} {other}");
    }

    /// The bytes of every file under `dir`.
    fn walk(dir: &Path) -> u64 {
        std::fs::read_dir(dir).unwrap().flatten().map(|e| if e.path().is_dir() { walk(&e.path()) } else { e.metadata().unwrap().len() }).sum()
    }
}
