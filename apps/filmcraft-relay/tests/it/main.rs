//! The relay as people meet it: a program that is killed and started again.

use filmcraft_collab::{ClientMsg, Op, Resume, ServerMsg, doc};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// A relay with a folder of its own.
struct Relay {
    port: u16,
    dir: PathBuf,
    program: Child,
}

impl Relay {
    fn start(test: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("filmcraft-relay-test-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let program = Self::run(port, &dir, "90");
        Self { port, dir, program }
    }

    fn run(port: u16, dir: &std::path::Path, linger: &str) -> Child {
        let program = Command::new(env!("CARGO_BIN_EXE_filmcraft-relay"))
            .args(["--once", "--port", &port.to_string(), "--journal"])
            .arg(dir.join("room.journal"))
            .env("FILMCRAFT_RELAY_LINGER", linger)
            .env_remove("FILMCRAFT_COLLAB_KEY")
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let until = Instant::now() + Duration::from_secs(20);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(Instant::now() < until, "the relay does not listen");
            std::thread::sleep(Duration::from_millis(20));
        }
        program
    }

    fn journal(&self) -> PathBuf {
        self.dir.join("room.journal")
    }

    /// End it without warning.
    fn kill(&mut self) {
        self.program.kill().unwrap();
        self.program.wait().unwrap();
    }

    fn start_again(&mut self, linger: &str) {
        self.program = Self::run(self.port, &self.dir, linger);
    }

    fn join(&self, doc: Option<Value>, resume: Option<Resume>) -> (Person, ServerMsg) {
        let stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut person = Person { reader: BufReader::new(stream) };
        person.say(&ClientMsg::Hello { name: "x".into(), key: None, version: Some("v".into()), doc, resume });
        let answer = person.hear();
        (person, answer)
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.program.kill();
        let _ = self.program.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct Person {
    reader: BufReader<TcpStream>,
}

impl Person {
    fn say(&mut self, msg: &ClientMsg) {
        writeln!(self.reader.get_mut(), "{}", serde_json::to_string(msg).unwrap()).unwrap();
    }

    fn hear(&mut self) -> ServerMsg {
        let mut line = String::new();
        self.reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    /// Change the project's name, and wait for the room's word on it.
    fn rename(&mut self, id: u64, name: &str) {
        let op: Op = serde_json::from_value(renaming(name)).unwrap();
        self.say(&ClientMsg::Op { id, patch: vec![op] });
        loop {
            match self.hear() {
                ServerMsg::Op { id: told, .. } if told == id => return,
                ServerMsg::Reject { why, .. } | ServerMsg::Error { why } => panic!("{why}"),
                _ => {}
            }
        }
    }
}

fn project() -> Value {
    doc::to_doc(&filmcraft_project::Project::default()).unwrap()
}

/// The one operation that renames the project.
fn renaming(name: &str) -> Value {
    let (before, mut after) = (project(), project());
    after["name"] = json!(name);
    serde_json::to_value(&filmcraft_collab::patch::diff(&before, &after, &[])[0]).unwrap()
}

fn welcome(answer: ServerMsg) -> (u32, u64, u64, Option<Value>, Option<usize>) {
    match answer {
        ServerMsg::Welcome { site, seq, room, doc, missed, .. } => (site, seq, room, doc, missed.map(|missed| missed.len())),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_change_the_room_confirmed_is_there_after_the_relay_is_killed() {
    let mut relay = Relay::start("killed");
    let (host, answer) = relay.join(Some(project()), None);
    let (host_site, _, room, _, _) = welcome(answer);
    let (mut guest, answer) = relay.join(None, None);
    let guest_site = welcome(answer).0;
    // the host goes, then the guest's change is confirmed, then the relay ends
    drop(host);
    guest.rename(1, "after the host left");
    relay.kill();
    relay.start_again("90");

    // the host is first to come back, with the project as it last knew it
    let was = Resume { room, seq: 0, sites: guest_site };
    let (_host, answer) = relay.join(Some(project()), Some(was));
    let (site, seq, same, _, missed) = welcome(answer);
    assert_eq!((same, seq, missed), (room, 1, Some(1)), "it is the room it was, and tells the host what it missed");
    assert!(site > host_site.max(guest_site), "nobody is given a site twice");
    // the guest has nothing to catch up on
    let (_guest, answer) = relay.join(Some(project()), Some(Resume { seq: 1, ..was }));
    assert_eq!(welcome(answer).4, Some(0));
    // and someone new is given the project with the change
    let (_new, answer) = relay.join(None, None);
    assert_eq!(welcome(answer).3.unwrap()["name"], "after the host left");
}

#[test]
fn a_journal_that_ends_with_half_a_line_goes_on_from_the_line_before() {
    let mut relay = Relay::start("half");
    let (mut host, _) = relay.join(Some(project()), None);
    host.rename(1, "one");
    relay.kill();
    let mut journal = std::fs::File::options().append(true).open(relay.journal()).unwrap();
    journal.write_all(br#"{"op":{"seq":2,"si"#).unwrap();
    relay.start_again("90");
    let (mut guest, answer) = relay.join(None, None);
    assert_eq!(welcome(answer).3.unwrap()["name"], "one");
    // what is written after it can be read in turn
    guest.rename(1, "two");
    relay.kill();
    relay.start_again("90");
    assert_eq!(welcome(relay.join(None, None).1).3.unwrap()["name"], "two");
}

#[test]
fn a_journal_that_cannot_be_read_is_kept_and_the_room_starts_empty() {
    let mut relay = Relay::start("unreadable");
    let (mut host, _) = relay.join(Some(project()), None);
    host.rename(1, "one");
    relay.kill();
    let text = std::fs::read_to_string(relay.journal()).unwrap();
    std::fs::write(relay.journal(), format!("not a journal\n{text}")).unwrap();
    relay.start_again("90");
    assert!(matches!(relay.join(None, None).1, ServerMsg::Error { .. }), "there is no project in the room");
    assert!(std::fs::read_to_string(relay.journal().with_extension("unreadable")).unwrap().ends_with(&text));
    assert!(matches!(relay.join(Some(project()), None).1, ServerMsg::Welcome { .. }), "and it can be opened again");
}

#[test]
fn the_journal_goes_when_the_room_does() {
    let mut relay = Relay::start("over");
    let (host, _) = relay.join(Some(project()), None);
    relay.kill();
    drop(host);
    assert!(relay.journal().is_file());
    // nobody comes back to it
    relay.start_again("1");
    assert!(relay.program.wait().unwrap().success());
    assert!(!relay.journal().exists());
}
