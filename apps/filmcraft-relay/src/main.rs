//! `filmcraft-relay`: the room of a live collaboration (prototype).
//!
//! One process is one room and one document. The first person offers the project
//! (`filmcraft --collab-host`), the others join it (`filmcraft --collab-join`). The relay puts
//! their changes in one order, refuses a change that would break the project, and hands the
//! current project to whoever joins. When the last person leaves, the room keeps the project a
//! while for whoever lost the connection and comes back, then it is empty again.
//!
//! It is also the room's media store: a connection whose first line is a `put` or a `get` carries
//! one media file, so people who lack a file of the project fetch it from here.
//!
//! The room writes every change to a journal before it confirms it ([`journal`]): a relay that is killed and
//! started again is the same room. The journal goes when the room does.
//!
//! Usage: `filmcraft-relay [--port 9900] [--bind 127.0.0.1] [--journal FILE]`. `FILMCRAFT_COLLAB_KEY`, when set,
//! is the key every person must present. The relay listens on this machine only unless `--bind`
//! says otherwise: the connection is not encrypted.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

mod journal;

use filmcraft_collab::room::Kept;
use filmcraft_collab::{ClientMsg, Room, ServerMsg, To};
use journal::Journal;
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::mpsc::{Sender, channel};

/// A line longer than this is not a message of ours (the largest is a whole project).
const MAX_LINE: u64 = 256 << 20;

/// How long a room opened with `--once` waits for someone while it is empty.
const NOBODY_CAME: std::time::Duration = std::time::Duration::from_secs(120);

/// How long a write to one connection may make no progress.
const SLOW_PEER: std::time::Duration = std::time::Duration::from_secs(20);

/// How long a connection may send nothing. A person in the room sends a line every few seconds to say
/// the connection is alive; one that went away without closing is let go, and what they held is free.
const SILENT_PEER: std::time::Duration = std::time::Duration::from_secs(20);

/// How long a room everyone has left keeps its document and media files, for whoever lost the connection
/// and comes back. `FILMCRAFT_RELAY_LINGER` (seconds) says otherwise.
const LINGER: std::time::Duration = std::time::Duration::from_secs(90);

/// The largest media file the store keeps.
const MAX_MEDIA: u64 = 16 << 30;

enum Event {
    Open(u64, TcpStream),
    Line(u64, String),
    Closed(u64),
}

struct Conn {
    out: TcpStream,
    /// Its site once `hello` was accepted.
    site: Option<u32>,
}

/// A line of the room's log, with when: the log is read beside the programs' own, to see what happened in which order.
macro_rules! note {
    ($($said:tt)*) => {
        eprintln!("{} {}", chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ"), format_args!($($said)*))
    };
}

fn main() -> ExitCode {
    let (mut port, mut bind) = (9900u16, "127.0.0.1".to_string());
    // `--once`: a room an editor opened for one session; it ends when the last person has left
    let mut once = false;
    let mut journal = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--once" {
            once = true;
            continue;
        }
        let parsed = match (a.as_str(), args.next()) {
            ("--port", Some(v)) => v.parse().map(|p| port = p).is_ok(),
            ("--bind", Some(v)) => {
                bind = v;
                true
            }
            ("--journal", Some(v)) => {
                journal = Some(PathBuf::from(v));
                true
            }
            _ => false,
        };
        if !parsed {
            eprintln!("usage: filmcraft-relay [--port 9900] [--bind 127.0.0.1] [--once] [--journal FILE]   (key: FILMCRAFT_COLLAB_KEY)");
            return ExitCode::from(2);
        }
    }
    let key = std::env::var("FILMCRAFT_COLLAB_KEY").ok().filter(|k| !k.is_empty());
    if key.is_none() && filmcraft_collab::room::open_to_others(&bind) {
        // without a key, whoever reaches the port reads and changes the project and its media
        eprintln!("filmcraft-relay: {bind} is reachable from other machines: set FILMCRAFT_COLLAB_KEY to a room key first");
        return ExitCode::from(2);
    }
    let listener = match TcpListener::bind((bind.as_str(), port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("filmcraft-relay: {bind}:{port}: {e}");
            return ExitCode::FAILURE;
        }
    };
    note!("filmcraft-relay: room open on {bind}:{port}{}", if key.is_some() { " (key required)" } else { " (no key)" });
    let (tx, rx) = channel();
    let store = Store { dir: std::env::temp_dir().join(format!("filmcraft-relay-{}", std::process::id())), key: key.clone() };
    // the project's media, for the people in the room only: not for the machine's other accounts
    let mut private = std::fs::DirBuilder::new();
    private.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut private, 0o700);
    if let Err(e) = private.create(&store.dir) {
        eprintln!("filmcraft-relay: {}: {e}", store.dir.display());
        return ExitCode::FAILURE;
    }
    note!("media files are kept in {} while the room is in use", store.dir.display());
    let accepting = store.clone();
    std::thread::spawn(move || accept(&listener, &tx, &accepting));

    let linger = std::env::var("FILMCRAFT_RELAY_LINGER").ok().and_then(|v| v.parse().ok()).map_or(LINGER, std::time::Duration::from_secs);
    // the port is this relay's, so the journal named after it is too
    let journal = journal.or_else(|| Journal::usual_place(port)).map(|path| {
        note!("the room is written down in {}", path.display());
        Rc::new(RefCell::new(Journal::new(path)))
    });
    if journal.is_none() {
        note!("no place to write the room down (see --journal): it is lost if this program ends without warning");
    }
    let mut room = taken_up(journal.as_ref(), key.as_deref()).unwrap_or_else(|| Room::new(key.clone()));
    write_down(&mut room, journal.as_ref());
    let mut conns: HashMap<u64, Conn> = HashMap::new();
    // since when everyone has been gone from a room that had a document
    let mut left = room.doc().is_some().then(std::time::Instant::now);
    loop {
        if room.peers() > 0 {
            left = None;
        }
        let event = match (left, once && room.peers() == 0) {
            (Some(since), _) => match rx.recv_timeout(linger.saturating_sub(since.elapsed())) {
                Ok(event) => event,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    note!("nobody came back: the room's document and media files are dropped");
                    store.empty();
                    if let Some(journal) = &journal {
                        journal.borrow_mut().remove();
                    }
                    room = Room::new(key.clone());
                    write_down(&mut room, journal.as_ref());
                    left = None;
                    if once {
                        break;
                    }
                    continue;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            },
            // a room opened for one session does not wait forever for its first person
            (None, true) => match rx.recv_timeout(NOBODY_CAME) {
                Ok(event) => event,
                Err(_) => {
                    note!("nobody is in the room: it closes");
                    break;
                }
            },
            (None, false) => match rx.recv() {
                Ok(event) => event,
                Err(_) => break,
            },
        };
        match event {
            Event::Open(id, out) => {
                conns.insert(id, Conn { out, site: None });
            }
            Event::Line(id, line) => {
                let was = room.id();
                on_line(&mut room, &mut conns, id, &line);
                // someone opened the room anew with a document of theirs: the files of the one before are not its files
                if room.id() != was {
                    note!("the room starts again from a new document: the media files of the one before are dropped");
                    store.empty();
                }
                if let Some(journal) = journal.as_ref().filter(|journal| journal.borrow().is_long()) {
                    shorten(&room, &mut journal.borrow_mut());
                }
            }
            Event::Closed(id) => {
                if let Some(site) = conns.remove(&id).and_then(|c| c.site) {
                    let out = room.leave(site);
                    route(&mut conns, out);
                    note!("site {site} left ({} here)", room.peers());
                    if room.peers() == 0 {
                        note!("the room is empty: it keeps its document for {} s, for whoever comes back", linger.as_secs());
                        left = Some(std::time::Instant::now());
                    }
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(&store.dir);
    ExitCode::SUCCESS
}

/// The room a relay at this port was when it ended without warning, if its journal says.
fn taken_up(journal: Option<&Rc<RefCell<Journal>>>, key: Option<&str>) -> Option<Room> {
    let mut journal = journal?.borrow_mut();
    let found = journal.read().and_then(|found| found.map(|(room, since)| Room::restore(key.map(str::to_string), room, since)).transpose());
    match found {
        Ok(room) => {
            let room = room?;
            note!("the room is taken up again where it was, at change #{}", room.seq());
            // a fresh file: the old one may end with half a line
            shorten(&room, &mut journal);
            Some(room)
        }
        Err(why) => {
            let aside = journal.set_aside().map_or_else(String::new, |path| format!("; it is kept as {}", path.display()));
            note!("the journal of the room before cannot be read ({why}){aside}");
            None
        }
    }
}

/// Have `room` write what it must remember to `journal` before it tells anyone.
fn write_down(room: &mut Room, journal: Option<&Rc<RefCell<Journal>>>) {
    if let Some(journal) = journal.cloned() {
        room.keep_with(Box::new(move |kept| journal.borrow_mut().keep(kept)));
    }
}

/// Start the journal over from the room as it is.
fn shorten(room: &Room, journal: &mut Journal) {
    if let Some(snapshot) = room.snapshot()
        && let Err(why) = journal.keep(&Kept::Room(snapshot))
    {
        note!("the journal could not start over: {why}");
        journal.put_off();
    }
}

fn accept(listener: &TcpListener, tx: &Sender<Event>, store: &Store) {
    for (id, stream) in listener.incoming().flatten().enumerate() {
        let id = id as u64;
        let _ = stream.set_nodelay(true);
        // someone who stopped reading is let go, not waited for: the room serves everyone from one loop
        let _ = stream.set_write_timeout(Some(SLOW_PEER));
        // nor is someone who went away without closing: reading ends, and the room hears they left
        let _ = stream.set_read_timeout(Some(SILENT_PEER));
        let Ok(mut out) = stream.try_clone() else { continue };
        let (tx, store) = (tx.clone(), store.clone());
        let serving = std::thread::Builder::new().name(format!("connection-{id}")).spawn(move || {
            let mut reader = BufReader::new(stream);
            let mut first = true;
            loop {
                let mut line = String::new();
                match (&mut reader).take(MAX_LINE).read_line(&mut line) {
                    Ok(n) if n > 0 && line.ends_with('\n') => {
                        if first {
                            first = false;
                            // a connection that opens with a transfer is one file to or from the store, nothing else
                            if let Ok(Transfer::Put { .. } | Transfer::Get { .. }) = serde_json::from_str(&line) {
                                let answer = store.transfer(&line, &mut reader, &mut out);
                                if let Err(why) = &answer {
                                    note!("media transfer refused: {why}");
                                    let _ = writeln!(out, "{}", serde_json::json!({"ok": false, "why": why}));
                                }
                                return;
                            }
                            let Ok(room_out) = out.try_clone() else { return };
                            if tx.send(Event::Open(id, room_out)).is_err() {
                                return;
                            }
                        }
                        if tx.send(Event::Line(id, line)).is_err() {
                            return;
                        }
                    }
                    _ => break,
                }
            }
            if !first {
                let _ = tx.send(Event::Closed(id));
            }
        });
        if let Err(e) = serving {
            // too many connections for this machine: this one is dropped, the room goes on
            note!("connection {id} not served: {e}");
        }
    }
}

/// The first line of a connection that carries one media file.
#[derive(serde::Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum Transfer {
    /// `size` bytes follow the line: keep them under `key`.
    Put { key: String, size: u64, room: Option<String> },
    /// Answer with a line `{"ok":true,"size":n}` and the `n` bytes kept under `key`.
    Get { key: String, room: Option<String> },
}

/// The media files of the room: one file per key in a folder of its own, emptied with the room.
#[derive(Clone)]
struct Store {
    dir: PathBuf,
    /// The room's key: a transfer must present it too.
    key: Option<String>,
}

impl Store {
    fn transfer(&self, line: &str, from: &mut BufReader<TcpStream>, out: &mut TcpStream) -> Result<(), String> {
        let key = match serde_json::from_str(line).map_err(|e| e.to_string())? {
            Transfer::Put { ref key, ref room, .. } | Transfer::Get { ref key, ref room }
                if !filmcraft_collab::room::media_key_ok(key) || *room != self.key =>
            {
                return Err("wrong room key or media key".into());
            }
            Transfer::Put { key, size, .. } => {
                if size > MAX_MEDIA {
                    return Err(format!("{size} bytes is more than this relay keeps"));
                }
                let (part, file) = (self.dir.join(format!("{key}.part-{}", std::process::id())), self.dir.join(&key));
                let mut to = std::fs::File::create(&part).map_err(|e| e.to_string())?;
                let got = std::io::copy(&mut from.take(size), &mut to).map_err(|e| e.to_string())?;
                if got != size {
                    let _ = std::fs::remove_file(&part);
                    return Err(format!("the file stopped at {got} of {size} bytes"));
                }
                std::fs::rename(&part, &file).map_err(|e| e.to_string())?;
                note!("media {key}: {size} bytes kept");
                return writeln!(out, "{}", serde_json::json!({"ok": true})).map_err(|e| e.to_string());
            }
            Transfer::Get { key, .. } => key,
        };
        let mut file = std::fs::File::open(self.dir.join(&key)).map_err(|_| format!("no media {key} here"))?;
        let size = file.metadata().map_err(|e| e.to_string())?.len();
        writeln!(out, "{}", serde_json::json!({"ok": true, "size": size})).map_err(|e| e.to_string())?;
        std::io::copy(&mut file, out).map_err(|e| e.to_string())?;
        note!("media {key}: {size} bytes sent");
        Ok(())
    }

    fn empty(&self) {
        for entry in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn on_line(room: &mut Room, conns: &mut HashMap<u64, Conn>, id: u64, line: &str) {
    let Some(conn) = conns.get_mut(&id) else { return };
    let refuse = |conn: &mut Conn, why: String| {
        note!("connection {id} refused: {why}");
        send(&mut conn.out, &ServerMsg::Error { why });
        let _ = conn.out.shutdown(Shutdown::Both);
    };
    let msg: ClientMsg = match serde_json::from_str(line) {
        Ok(m) => m,
        Err(e) => return refuse(conn, format!("unreadable message: {e}")),
    };
    let out = match conn.site {
        Some(site) => {
            let out = room.handle(site, msg);
            for (_, m) in &out {
                match m {
                    ServerMsg::Op { seq, site, patch, .. } => {
                        note!("#{seq} site {site}: {} operation(s), {} bytes", patch.len(), line.len());
                        // FILMCRAFT_RELAY_LOG=ops: the start of each change too, to see what an edit sends
                        if std::env::var("FILMCRAFT_RELAY_LOG").is_ok_and(|v| v == "ops") {
                            eprintln!("    {}", line.trim_end().chars().take(700).collect::<String>());
                        }
                    }
                    ServerMsg::Reject { why, .. } => note!("site {site}: change refused ({why})"),
                    _ => {}
                }
            }
            out
        }
        None => match room.join(msg) {
            Ok((site, out)) => {
                conn.site = Some(site);
                note!("site {site} joined ({} here, change #{})", room.peers(), room.seq());
                out
            }
            Err(why) => return refuse(conn, why),
        },
    };
    route(conns, out);
}

fn route(conns: &mut HashMap<u64, Conn>, out: Vec<(To, ServerMsg)>) {
    for (to, msg) in out {
        for conn in conns.values_mut() {
            let wanted = match (to, conn.site) {
                (_, None) => false,
                (To::All, _) => true,
                (To::One(site), Some(s)) => s == site,
                (To::Others(site), Some(s)) => s != site,
            };
            if wanted {
                send(&mut conn.out, &msg);
            }
        }
    }
}

/// Whether the message went out whole. A connection that takes none of it within [`SLOW_PEER`], or
/// is gone, is shut: a line cut short would garble everything after it, and shutting it ends its
/// reader thread, which is what takes the person out of the room.
fn send(out: &mut TcpStream, msg: &ServerMsg) -> bool {
    let Ok(mut line) = serde_json::to_string(msg) else { return true };
    line.push('\n');
    let sent = out.write_all(line.as_bytes()).is_ok();
    if !sent {
        let _ = out.shutdown(Shutdown::Both);
    }
    sent
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn someone_who_stops_reading_is_let_go_instead_of_holding_the_room() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut idle = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut out, _) = listener.accept().unwrap();
        out.set_write_timeout(Some(std::time::Duration::from_millis(50))).unwrap();
        let msg = ServerMsg::Presence { site: 1, data: serde_json::json!({"note": "x".repeat(60_000)}) };
        // `idle` reads nothing: once the buffers between the two are full, a send gives up
        let sends = (0..10_000).take_while(|_| send(&mut out, &msg)).count();
        assert!(sends < 10_000, "a send to someone who never reads comes back");
        assert!(!send(&mut out, &msg), "and that connection is shut");
        // its other end reads what did arrive, then the end
        let mut rest = Vec::new();
        idle.read_to_end(&mut rest).unwrap();
    }
}
