//! Live collaboration between sessions: a room in memory, real projects, real commands.

use filmcraft_collab::{ClientMsg, Room, To, doc};
use filmcraft_engine::collab::{Link, MediaDone, MediaJob, MediaLink};
use filmcraft_engine::{Event, Session};
use filmcraft_project::{ClipId, TrackId};
use filmcraft_time::Tick;
use serde_json::{Value, json};
use std::sync::mpsc::{Receiver, Sender, channel};

struct Peer {
    s: Session,
    site: u32,
    /// What the session sent and the room has not read yet.
    sent: Receiver<String>,
    inbox: Sender<String>,
    /// The media transfers the session asks its host for, and where the host answers.
    jobs: Receiver<MediaJob>,
    done: Sender<MediaDone>,
}

/// A room and the sessions in it. Nothing travels until [`Net::settle`]: commands run on two
/// sessions before it are concurrent.
struct Net {
    room: Room,
    peers: Vec<Peer>,
}

impl Net {
    /// A hosts the demo project, B joins with an empty session.
    fn pair() -> Self {
        let mut net = Net { room: Room::new(None), peers: Vec::new() };
        let mut a = Session::default();
        a.execute("file.openDemoProject", json!({})).unwrap();
        net.add(a, "A", true);
        net.add(Session::default(), "B", false);
        net.settle();
        net
    }

    fn add(&mut self, s: Session, name: &str, host: bool) {
        // whoever joins stands for another machine: it takes shared files from the store
        self.add_on(s, name, host, !host);
    }

    /// `always_fetch`: this one's disk is not the others'.
    fn add_on(&mut self, mut s: Session, name: &str, host: bool, always_fetch: bool) {
        let (to_room, sent) = channel();
        let (inbox, recv) = channel();
        let (jobs_tx, jobs) = channel();
        let (done, done_rx) = channel();
        let media = Some(MediaLink { jobs: jobs_tx, done: done_rx, always_fetch });
        s.collab_start(Link { send: Box::new(move |line| to_room.send(line).is_ok()), recv, media }, name, None, host).unwrap();
        let hello: ClientMsg = serde_json::from_str(&sent.recv().unwrap()).unwrap();
        let (site, out) = self.room.join(hello).unwrap();
        self.peers.push(Peer { s, site, sent, inbox, jobs, done });
        self.deliver(out);
        self.settle();
    }

    fn deliver(&mut self, out: Vec<(To, filmcraft_collab::ServerMsg)>) {
        for (to, msg) in out {
            let line = serde_json::to_string(&msg).unwrap();
            for p in &self.peers {
                if match to {
                    To::All => true,
                    To::One(site) => p.site == site,
                    To::Others(site) => p.site != site,
                } {
                    p.inbox.send(line.clone()).unwrap();
                }
            }
        }
    }

    /// Carry messages both ways until nobody has anything left to say.
    fn settle(&mut self) {
        for _ in 0..20 {
            let mut moved = false;
            for i in 0..self.peers.len() {
                self.peers[i].s.collab_pump();
                while let Ok(line) = self.peers[i].sent.try_recv() {
                    moved = true;
                    let out = self.room.handle(self.peers[i].site, serde_json::from_str(&line).unwrap());
                    self.deliver(out);
                }
            }
            if !moved {
                self.peers.iter_mut().for_each(|p| p.s.collab_pump());
                return;
            }
        }
        panic!("the room never settles");
    }

    fn a(&mut self) -> &mut Session {
        &mut self.peers[0].s
    }
    fn b(&mut self) -> &mut Session {
        &mut self.peers[1].s
    }

    /// Both sessions and the room hold the same sound document.
    fn agree(&mut self) -> Value {
        let (a, b) = (shared(self.a()), shared(self.b()));
        assert_eq!(a, b, "the two sessions differ");
        let mut room = self.room.doc().unwrap().clone();
        doc::LOCAL_KEYS.iter().for_each(|k| drop(room.as_object_mut().unwrap().remove(*k)));
        assert_eq!(a, room, "the sessions differ from the room");
        doc::check(&self.a().project).unwrap();
        a
    }
}

/// The part of a session's project that is shared.
fn shared(s: &Session) -> Value {
    let mut d = doc::to_doc(&s.project).unwrap();
    doc::LOCAL_KEYS.iter().for_each(|k| drop(d.as_object_mut().unwrap().remove(*k)));
    d
}

fn seconds(x: f64) -> Tick {
    Tick::from_seconds_f64(x)
}

fn place(s: &mut Session, clip: ClipId, track: TrackId, at: Tick) -> filmcraft_engine::Result<Value> {
    s.execute("timeline.move", json!({"moves": [{"clip": clip.0, "track": track.0, "time": at.0}], "insert": false, "linked": false}))
}

fn where_is(s: &Session, clip: ClipId) -> Option<(TrackId, Tick)> {
    s.active_sequence().unwrap().find_item(clip).map(|(track, item)| (track, item.start))
}

fn clips(s: &Session) -> Vec<u64> {
    let mut ids: Vec<u64> = s.active_sequence().unwrap().all_tracks().flat_map(|t| t.items.iter().map(|i| i.id.0)).collect();
    ids.sort_unstable();
    ids
}

fn errors(s: &mut Session) -> usize {
    s.events.drain(..).filter(|e| matches!(e, Event::Toast { error: true, .. })).count()
}

/// The demo's second and third tracks of each kind, and a clip of each second track.
struct Demo {
    v1_clip: ClipId,
    v2_clip: ClipId,
    a2_clip: ClipId,
    v3: TrackId,
    a3: TrackId,
}

fn demo(s: &Session) -> Demo {
    let q = s.active_sequence().unwrap();
    Demo {
        v1_clip: q.video_tracks[0].items[0].id,
        v2_clip: q.video_tracks[1].items[0].id,
        a2_clip: q.audio_tracks[1].items[0].id,
        v3: q.video_tracks[2].id,
        a3: q.audio_tracks[2].id,
    }
}

#[test]
fn whoever_joins_gets_the_project_and_then_every_edit() {
    let mut net = Net::pair();
    let before = net.agree();
    let d = demo(net.a());

    place(net.a(), d.v2_clip, d.v3, seconds(2.0)).unwrap();
    net.settle();
    assert_ne!(net.agree(), before);
    assert_eq!(where_is(net.b(), d.v2_clip), Some((d.v3, seconds(2.0))));

    // and back the other way
    place(net.b(), d.a2_clip, d.a3, seconds(1.0)).unwrap();
    net.settle();
    net.agree();
    assert_eq!(where_is(net.a(), d.a2_clip), Some((d.a3, seconds(1.0))));
}

#[test]
fn edits_made_at_the_same_moment_to_different_clips_all_stay() {
    let mut net = Net::pair();
    let d = demo(net.a());
    place(net.a(), d.v2_clip, d.v3, seconds(5.0)).unwrap();
    place(net.b(), d.a2_clip, d.a3, seconds(0.0)).unwrap();
    net.settle();
    net.agree();
    assert_eq!(where_is(net.b(), d.v2_clip), Some((d.v3, seconds(5.0))));
    assert_eq!(where_is(net.a(), d.a2_clip), Some((d.a3, seconds(0.0))));
    assert_eq!((errors(net.a()), errors(net.b())), (0, 0));
}

#[test]
fn clips_created_at_the_same_moment_get_different_ids() {
    let mut net = Net::pair();
    let d = demo(net.a());
    let base = clips(net.a());
    // each makes a copy of a clip (a drag with the copy modifier)
    let copy = |s: &mut Session, clip: ClipId, track: TrackId| {
        s.execute(
            "timeline.move",
            json!({"moves": [{"clip": clip.0, "track": track.0, "time": seconds(40.0).0}], "insert": false, "linked": false, "copy": true}),
        )
        .unwrap();
    };
    copy(net.a(), d.v2_clip, d.v3);
    copy(net.b(), d.a2_clip, d.a3);
    let (only_a, only_b) = (clips(net.a()), clips(net.b()));
    assert!(only_a.len() > base.len() && only_b.len() > base.len(), "each copy made a clip");

    net.settle();
    net.agree();
    let both = clips(net.a());
    assert_eq!(both.len(), only_a.len() + only_b.len() - base.len(), "neither copy replaced the other's");
    assert!(both.windows(2).all(|w| w[0] != w[1]));
}

#[test]
fn undo_takes_back_ones_own_edit_and_keeps_the_others() {
    let mut net = Net::pair();
    let d = demo(net.a());
    let (v2_home, a2_home) = (where_is(net.a(), d.v2_clip), where_is(net.a(), d.a2_clip));
    place(net.a(), d.v2_clip, d.v3, seconds(5.0)).unwrap();
    net.settle();
    place(net.b(), d.a2_clip, d.a3, seconds(0.0)).unwrap();
    net.settle();

    net.a().execute("edit.undo", json!({})).unwrap();
    net.settle();
    net.agree();
    assert_eq!(where_is(net.b(), d.v2_clip), v2_home, "A's move is undone for everyone");
    assert_ne!(where_is(net.a(), d.a2_clip), a2_home, "B's later move is not");

    // B has nothing of A's to undo: its own step is the one that goes
    net.b().execute("edit.undo", json!({})).unwrap();
    net.settle();
    net.agree();
    assert_eq!(where_is(net.a(), d.a2_clip), a2_home);

    net.a().execute("edit.redo", json!({})).unwrap();
    net.settle();
    net.agree();
    assert_eq!(where_is(net.b(), d.v2_clip), Some((d.v3, seconds(5.0))));
    assert_eq!(where_is(net.b(), d.a2_clip), a2_home, "redo brings back A's move only");
}

#[test]
fn two_clips_dropped_on_the_same_spot_at_once_leave_one_there_and_tell_the_other() {
    let mut net = Net::pair();
    let d = demo(net.a());
    let v1_home = where_is(net.a(), d.v1_clip);
    place(net.a(), d.v2_clip, d.v3, seconds(0.0)).unwrap();
    place(net.b(), d.v1_clip, d.v3, seconds(0.0)).unwrap();
    net.settle();
    net.agree();
    // A's drop reached the room first; B's clip is back where it was and B is told
    assert_eq!(where_is(net.b(), d.v2_clip), Some((d.v3, seconds(0.0))));
    assert_eq!(where_is(net.b(), d.v1_clip), v1_home);
    assert_eq!(errors(net.a()), 0);
    assert!(errors(net.b()) > 0);
}

#[test]
fn opening_another_project_leaves_the_room_without_touching_it() {
    let mut net = Net::pair();
    let before = net.room.doc().unwrap().clone();
    net.b().execute("file.newProject", json!({"force": true})).unwrap();
    net.settle();
    assert_eq!(net.b().execute("collab.status", json!({})).unwrap()["state"], "off");
    assert_eq!(net.a().execute("collab.status", json!({})).unwrap()["state"], "live");
    assert_eq!(net.room.doc().unwrap(), &before);
}

fn select(s: &mut Session, clips: &[ClipId]) {
    let ids: Vec<u64> = clips.iter().map(|c| c.0).collect();
    s.execute("timeline.select", json!({"clips": ids, "add": false, "toggle": false, "linked": false})).unwrap();
}

#[test]
fn a_clip_someone_has_selected_is_theirs_until_they_let_go() {
    let mut net = Net::pair();
    let d = demo(net.a());
    let home = where_is(net.a(), d.v2_clip);
    select(net.a(), &[d.v2_clip]);
    net.settle();
    assert_eq!(net.b().collab_holder(d.v2_clip), Some(net.peers[0].site));
    assert_eq!(net.a().collab_holder(d.v2_clip), None, "one's own clip is not held against oneself");

    // B can neither select it nor move it, and is told why
    select(net.b(), &[d.v2_clip]);
    net.settle();
    assert!(!net.b().state.selection.contains(&d.v2_clip));
    errors(net.b());
    let _ = place(net.b(), d.v2_clip, d.v3, seconds(5.0));
    net.settle();
    net.agree();
    assert_eq!(where_is(net.b(), d.v2_clip), home);
    assert!(errors(net.b()) > 0);
    // nor change it from the side: a clip dropped onto it would cut it
    let _ = place(net.b(), d.v1_clip, home.unwrap().0, home.unwrap().1);
    net.settle();
    net.agree();
    assert_eq!(where_is(net.a(), d.v2_clip), home);

    // A can, and once A selects something else the clip is free again
    place(net.a(), d.v2_clip, d.v3, seconds(5.0)).unwrap();
    select(net.a(), &[]);
    net.settle();
    assert_eq!(net.b().collab_holder(d.v2_clip), None);
    place(net.b(), d.v2_clip, d.v3, seconds(9.0)).unwrap();
    net.settle();
    net.agree();
    assert_eq!(where_is(net.a(), d.v2_clip), Some((d.v3, seconds(9.0))));
}

#[test]
fn two_people_who_select_the_same_clip_at_once_leave_it_to_one() {
    let mut net = Net::pair();
    let d = demo(net.a());
    select(net.a(), &[d.v2_clip]);
    select(net.b(), &[d.v2_clip]);
    net.settle();
    let has = |s: &Session| s.state.selection.contains(&d.v2_clip);
    assert!(has(net.a()) != has(net.b()), "exactly one of them keeps it selected");
}

#[test]
fn what_someone_held_is_free_when_they_leave() {
    let mut net = Net::pair();
    let d = demo(net.a());
    select(net.b(), &[d.v2_clip]);
    net.settle();
    assert!(net.a().collab_holder(d.v2_clip).is_some());
    let gone = net.peers.pop().unwrap();
    let out = net.room.leave(gone.site);
    net.deliver(out);
    net.settle();
    assert_eq!(net.a().collab_holder(d.v2_clip), None);
}

/// A one-second silent WAV file.
fn wav(path: &std::path::Path) {
    let samples = 8000u32;
    let mut b = Vec::new();
    b.extend(b"RIFF");
    b.extend((36 + samples * 2).to_le_bytes());
    b.extend(b"WAVEfmt ");
    b.extend(16u32.to_le_bytes());
    b.extend([1u16.to_le_bytes(), 1u16.to_le_bytes()].concat());
    b.extend(8000u32.to_le_bytes());
    b.extend(16000u32.to_le_bytes());
    b.extend([2u16.to_le_bytes(), 16u16.to_le_bytes()].concat());
    b.extend(b"data");
    b.extend((samples * 2).to_le_bytes());
    b.resize(b.len() + samples as usize * 2, 0);
    std::fs::write(path, b).unwrap();
}

#[test]
fn a_file_one_person_imports_is_sent_to_the_store_and_fetched_by_the_other() {
    let dir = std::env::temp_dir().join(format!("filmcraft-collab-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (original, fetched) = (dir.join("voice.wav"), dir.join("fetched-voice.wav"));
    wav(&original);
    let path = original.to_str().unwrap().to_string();

    let mut net = Net::pair();
    net.a().execute("file.import", json!({"paths": [path]})).unwrap();
    net.settle();
    net.agree();
    // A's host is asked to send the file; B is asked for nothing while the store does not have it
    let upload = net.peers[0].jobs.try_recv().unwrap();
    assert!(matches!(&upload, MediaJob::Upload { path: p, .. } if *p == path), "{upload:?}");
    assert!(net.peers[1].jobs.try_recv().is_err());

    net.peers[0].done.send(MediaDone::Uploaded { path: path.clone(), key: "1f40-00".into(), size: 16044 }).unwrap();
    net.settle();
    let download = net.peers[1].jobs.try_recv().unwrap();
    assert_eq!(download, MediaJob::Download { path: path.clone(), key: "1f40-00".into(), size: 16044 });
    assert!(net.peers[0].jobs.try_recv().is_err(), "whoever sent a file does not fetch it");

    // B's host fetched it somewhere else: B opens that file, and the project still names the shared path
    std::fs::copy(&original, &fetched).unwrap();
    net.peers[1].done.send(MediaDone::Downloaded { path: path.clone(), file: fetched.to_str().unwrap().into() }).unwrap();
    net.settle();
    net.agree();
    assert_eq!(net.b().media.follow(&path).unwrap(), fetched.to_str().unwrap());
    assert_eq!(net.b().execute("media.findMissing", json!({})).unwrap()["missing"], json!([]));
    assert!(net.peers[1].jobs.try_recv().is_err(), "a file is fetched once");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_file_already_at_the_path_is_kept_only_if_it_is_the_shared_one() {
    let dir = std::env::temp_dir().join(format!("filmcraft-collab-test-same-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let paths: Vec<String> = ["one.wav", "two.wav"].iter().map(|n| dir.join(n).to_str().unwrap().to_string()).collect();
    paths.iter().for_each(|p| wav(std::path::Path::new(p)));

    let mut net = Net::pair();
    // C shares A's disk: both files are at their paths for it
    net.add_on(Session::default(), "C", false, false);
    net.settle();
    net.a().execute("file.import", json!({"paths": paths})).unwrap();
    net.settle();
    let id = filmcraft_engine::relink::identity_of(&*net.a().services, &paths[0]).unwrap();
    // the store has the first file as it is on disk, and something else under the second's path
    let done = &net.peers[0].done;
    done.send(MediaDone::Uploaded { path: paths[0].clone(), key: format!("{:x}-{:016x}", id.size, id.fingerprint), size: id.size }).unwrap();
    done.send(MediaDone::Uploaded { path: paths[1].clone(), key: "10-00".into(), size: 16 }).unwrap();
    net.settle();
    let jobs: Vec<MediaJob> = net.peers[2].jobs.try_iter().collect();
    assert_eq!(jobs, [MediaJob::Download { path: paths[1].clone(), key: "10-00".into(), size: 16 }]);
    std::fs::remove_dir_all(&dir).unwrap();
}
