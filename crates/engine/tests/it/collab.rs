//! Live collaboration between sessions: a room in memory, real projects, real commands.

use filmcraft_collab::room::Kept;
use filmcraft_collab::{ClientMsg, Room, To, doc};
use filmcraft_engine::collab::{Link, LinkEvent, MediaDone, MediaJob, MediaLink};
use filmcraft_engine::{Event, Session};
use filmcraft_project::{ClipId, TrackId};
use filmcraft_time::Tick;
use serde_json::{Value, json};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

struct Peer {
    s: Session,
    site: u32,
    /// What the session sent and the room has not read yet.
    sent: Receiver<String>,
    inbox: Sender<LinkEvent>,
    /// Its connection is lost: nothing travels either way.
    away: bool,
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
        self.peers.push(Peer { s, site, sent, inbox, away: false, jobs, done });
        self.deliver(out);
        self.settle();
    }

    fn deliver(&mut self, out: Vec<(To, filmcraft_collab::ServerMsg)>) {
        for (to, msg) in out {
            let line = serde_json::to_string(&msg).unwrap();
            for p in self.peers.iter().filter(|p| !p.away) {
                if match to {
                    To::All => true,
                    To::One(site) => p.site == site,
                    To::Others(site) => p.site != site,
                } {
                    p.inbox.send(LinkEvent::Line(line.clone())).unwrap();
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
                    // what is sent on a lost connection arrives nowhere
                    if self.peers[i].away {
                        continue;
                    }
                    moved = true;
                    let out = match serde_json::from_str(&line).unwrap() {
                        // a new connection: the room knows this person by a new site
                        hello @ ClientMsg::Hello { .. } => {
                            let (site, out) = self.room.join(hello).unwrap();
                            self.peers[i].site = site;
                            out
                        }
                        msg => self.room.handle(self.peers[i].site, msg),
                    };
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

    /// Peer `i` loses its connection. What it has sent reaches the room first when `heard`, and
    /// the others, but no answer reaches it. The room hears it left.
    fn cut(&mut self, i: usize, heard: bool) {
        self.peers[i].s.collab_pump();
        self.peers[i].away = !heard;
        while let Ok(line) = self.peers[i].sent.try_recv() {
            if heard {
                let out = self.room.handle(self.peers[i].site, serde_json::from_str(&line).unwrap());
                self.peers[i].away = true;
                self.deliver(out);
                self.peers[i].away = false;
            }
        }
        self.peers[i].away = true;
        let out = self.room.leave(self.peers[i].site);
        self.deliver(out);
        self.peers[i].inbox.send(LinkEvent::Down).unwrap();
        self.settle();
    }

    /// Peer `i` has a connection again.
    fn back(&mut self, i: usize) {
        self.peers[i].away = false;
        self.peers[i].inbox.send(LinkEvent::Up).unwrap();
        self.settle();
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
fn what_someone_has_selected_is_free_while_they_rest_and_theirs_when_they_go_on() {
    let mut net = Net::pair();
    let d = demo(net.a());
    let home = where_is(net.a(), d.v2_clip);
    // A moves a clip: it stays selected, as a clip does after a drag
    select(net.a(), &[d.v2_clip]);
    net.settle();
    assert!(place(net.b(), d.v2_clip, d.v3, seconds(5.0)).is_err(), "A is working on it");

    // A looks elsewhere, the clip still selected
    net.a().collab_rest(true);
    net.settle();
    assert_eq!(net.b().collab_holder(d.v2_clip), None);
    place(net.b(), d.v2_clip, d.v3, seconds(5.0)).unwrap();
    net.settle();
    net.agree();
    assert_ne!(where_is(net.a(), d.v2_clip), home, "B's change stands at A's");

    // A goes on with what is still selected there: it is A's again
    assert!(net.a().state.selection.contains(&d.v2_clip));
    net.a().collab_rest(false);
    net.settle();
    assert_eq!(net.b().collab_holder(d.v2_clip), Some(net.peers[0].site));
    assert!(place(net.b(), d.v2_clip, d.v3, seconds(9.0)).is_err());
}

#[test]
fn a_clip_left_selected_goes_to_whoever_takes_it_up() {
    let mut net = Net::pair();
    let d = demo(net.a());
    select(net.a(), &[d.v1_clip, d.v2_clip]);
    net.settle();
    net.a().collab_rest(true);
    net.settle();
    net.a().events.clear();

    select(net.b(), &[d.v2_clip]);
    net.settle();
    assert_eq!(net.a().collab_holder(d.v2_clip), Some(net.peers[1].site), "B has it now");
    // at A's it is no longer selected, and A, who was not reaching for it, is told nothing
    assert!(!net.a().state.selection.contains(&d.v2_clip) && net.a().state.selection.contains(&d.v1_clip));
    assert!(!net.a().events.iter().any(|e| matches!(e, Event::Toast { .. })));

    // A goes on: what is left of the selection is A's, B's clip stays B's
    net.a().collab_rest(false);
    net.settle();
    assert_eq!(net.b().collab_holder(d.v1_clip), Some(net.peers[0].site));
    assert_eq!(net.a().collab_holder(d.v2_clip), Some(net.peers[1].site));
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
fn an_edit_that_would_change_a_clip_someone_holds_is_refused_at_once_and_says_who() {
    let mut net = Net::pair();
    let d = demo(net.a());
    let home = where_is(net.a(), d.v2_clip).unwrap();
    select(net.a(), &[d.v2_clip]);
    net.settle();
    let (before, steps) = (shared(net.b()), net.b().history.undo.len());

    // Dropped onto the clip A holds, B's own clip would cut it. Nothing has travelled yet: B is told now, by name.
    let refused = place(net.b(), d.v1_clip, home.0, home.1).unwrap_err().to_string();
    assert!(refused.contains("A is working on"), "{refused}");
    assert_eq!(shared(net.b()), before, "the project is as it was before the room hears of anything");
    assert_eq!(net.b().history.undo.len(), steps, "a refused edit is not an undo step");
    let refusal = net.b().collab_refusal().unwrap();
    assert_eq!((refusal.clip, refusal.by.map(|(site, _)| site)), (Some(d.v2_clip), Some(net.peers[0].site)));
    let seq = net.room.seq();
    net.settle();
    assert_eq!(net.room.seq(), seq, "and the room was sent no change");

    // an edit that leaves the held clip alone goes through, and a later refusal is a new one
    place(net.b(), d.v1_clip, d.v3, seconds(20.0)).unwrap();
    net.settle();
    net.agree();
    assert!(place(net.b(), d.v2_clip, d.v3, seconds(5.0)).is_err());
    assert!(net.b().collab_refusal().unwrap().serial > refusal.serial);
}

fn pending(s: &mut Session) -> u64 {
    s.execute("collab.status", json!({})).unwrap()["pending"].as_u64().unwrap()
}

#[test]
fn whoever_loses_the_connection_goes_on_and_is_caught_up_when_it_is_back() {
    let mut net = Net::pair();
    let d = demo(net.a());
    let home = where_is(net.a(), d.a2_clip);
    net.cut(1, false);
    assert!(net.b().collab_offline() && !net.a().collab_offline());
    assert_eq!(net.a().collab_peers().len(), 0, "for A, B has left");

    // each goes on: A in the room, B with nobody to tell
    place(net.a(), d.v1_clip, d.v3, seconds(20.0)).unwrap();
    place(net.b(), d.a2_clip, d.a3, seconds(12.0)).unwrap();
    net.settle();
    assert_eq!(where_is(net.b(), d.a2_clip), Some((d.a3, seconds(12.0))), "B's edit stands at B's");
    assert_eq!(where_is(net.a(), d.a2_clip), home, "and has not reached A");
    assert_eq!(pending(net.b()), 1);

    let steps = net.b().history.undo.len();
    net.back(1);
    assert!(!net.b().collab_offline());
    net.agree();
    assert_eq!(where_is(net.a(), d.a2_clip), Some((d.a3, seconds(12.0))));
    assert_eq!(where_is(net.b(), d.v1_clip), Some((d.v3, seconds(20.0))));
    assert_eq!(net.a().collab_peers().len(), 1, "B is in the room again");

    // B's undo history is as it was: it takes back B's edit and leaves the one A made meanwhile
    assert_eq!(net.b().history.undo.len(), steps);
    net.b().execute("edit.undo", json!({})).unwrap();
    net.settle();
    net.agree();
    assert_eq!(where_is(net.a(), d.a2_clip), home);
    assert_eq!(where_is(net.a(), d.v1_clip), Some((d.v3, seconds(20.0))));
}

#[test]
fn a_change_the_room_had_when_the_connection_went_is_not_made_twice() {
    let mut net = Net::pair();
    let d = demo(net.a());
    place(net.b(), d.v2_clip, d.v3, seconds(5.0)).unwrap();
    // the room orders it and tells A; B never hears
    net.cut(1, true);
    let ordered = net.room.seq();
    assert_eq!(where_is(net.a(), d.v2_clip), Some((d.v3, seconds(5.0))));
    assert_eq!(pending(net.b()), 1, "B still waits for the room's word on it");

    net.back(1);
    net.agree();
    assert_eq!(pending(net.b()), 0);
    assert_eq!(net.room.seq(), ordered, "B learned its change was ordered and did not send it again");
}

#[test]
fn a_room_that_no_longer_has_what_was_missed_sends_the_whole_project() {
    let mut net = Net::pair();
    let d = demo(net.a());
    net.room.remember(1);
    place(net.b(), d.a2_clip, d.a3, seconds(3.0)).unwrap();
    net.settle();
    net.cut(1, false);
    place(net.a(), d.v1_clip, d.v3, seconds(20.0)).unwrap();
    place(net.a(), d.v2_clip, d.v3, seconds(5.0)).unwrap();
    place(net.b(), d.a2_clip, d.a3, seconds(12.0)).unwrap();
    net.settle();

    net.back(1);
    net.agree();
    assert_eq!(where_is(net.b(), d.v1_clip), Some((d.v3, seconds(20.0))));
    assert_eq!(where_is(net.b(), d.v2_clip), Some((d.v3, seconds(5.0))));
    assert_eq!(where_is(net.a(), d.a2_clip), Some((d.a3, seconds(12.0))), "what B did meanwhile is sent on top");
    // Which of A's changes an undo step of B's holds is no longer known: restoring one could take A's back.
    assert!(!net.b().history.can_undo());
}

#[test]
fn a_room_everyone_lost_starts_again_from_whoever_comes_back_first() {
    let mut net = Net::pair();
    let d = demo(net.a());
    let before: Vec<u32> = net.peers.iter().map(|p| p.site).collect();
    net.cut(0, false);
    net.cut(1, false);
    place(net.a(), d.v1_clip, d.v3, seconds(20.0)).unwrap();
    place(net.b(), d.a2_clip, d.a3, seconds(12.0)).unwrap();
    // the room is gone with what it knew, and another one is opened at its address
    net.room = Room::new(None);

    net.back(0);
    assert!(!net.a().collab_offline());
    assert_eq!(pending(net.a()), 0, "the room started from A's project, A's edit included");
    net.back(1);
    net.agree();
    assert_eq!(where_is(net.b(), d.v1_clip), Some((d.v3, seconds(20.0))));
    assert_eq!(where_is(net.a(), d.a2_clip), Some((d.a3, seconds(12.0))));

    // Nobody is given the id range of someone who was in the room before: an id made there may still be on its way.
    net.add(Session::default(), "C", false);
    let mut now: Vec<u32> = net.peers.iter().map(|p| p.site).collect();
    assert!(now.iter().all(|site| before.iter().all(|old| site > old)), "{now:?} after {before:?}");
    now.dedup();
    assert_eq!(now.len(), 3);
    net.agree();
}

/// What the room writes down from now on, one line each.
fn written_down(net: &mut Net) -> Arc<Mutex<Vec<String>>> {
    let line = |kept: &Kept| serde_json::to_string(kept).unwrap();
    let lines = Arc::new(Mutex::new(vec![line(&Kept::Room(net.room.snapshot().unwrap()))]));
    let into = lines.clone();
    net.room.keep_with(Box::new(move |kept| {
        into.lock().unwrap().push(line(kept));
        Ok(())
    }));
    lines
}

/// The room started again from what it wrote down, as a relay that was killed does.
fn taken_up(lines: &Mutex<Vec<String>>) -> Room {
    let mut kept: Vec<Kept> = lines.lock().unwrap().iter().map(|line| serde_json::from_str(line).unwrap()).collect();
    let Kept::Room(room) = kept.remove(0) else { panic!("a room comes first") };
    Room::restore(None, room, kept).unwrap()
}

#[test]
fn a_confirmed_change_survives_the_room_whoever_comes_back_first() {
    for first in [0, 1] {
        let mut net = Net::pair();
        let d = demo(net.a());
        let home = where_is(net.a(), d.a2_clip);
        let lines = written_down(&mut net);
        // A's connection goes; B's change is confirmed after that; then the room ends
        net.cut(0, false);
        place(net.b(), d.a2_clip, d.a3, seconds(12.0)).unwrap();
        net.settle();
        assert_eq!(pending(net.b()), 0, "B was told its change is in");
        net.cut(1, false);
        place(net.a(), d.v1_clip, d.v3, seconds(20.0)).unwrap();
        net.room = taken_up(&lines);

        net.back(first);
        net.back(1 - first);
        net.agree();
        assert_eq!(where_is(net.a(), d.a2_clip), Some((d.a3, seconds(12.0))), "peer {first} came back first");
        assert_eq!(where_is(net.b(), d.v1_clip), Some((d.v3, seconds(20.0))), "what A did meanwhile is sent");
        assert_eq!(net.room.seq(), 2, "each change was made once");
        // and it is still B's own change to take back
        net.b().execute("edit.undo", json!({})).unwrap();
        net.settle();
        net.agree();
        assert_eq!(where_is(net.a(), d.a2_clip), home);
        assert_eq!(where_is(net.a(), d.v1_clip), Some((d.v3, seconds(20.0))));
    }
}

#[test]
fn a_change_the_room_cannot_write_down_is_not_confirmed() {
    let mut net = Net::pair();
    let d = demo(net.a());
    let home = where_is(net.a(), d.a2_clip);
    net.room.keep_with(Box::new(|_| Err("the disk is full".into())));
    errors(net.b());
    place(net.b(), d.a2_clip, d.a3, seconds(12.0)).unwrap();
    net.settle();
    net.agree();
    assert_eq!(where_is(net.b(), d.a2_clip), home, "B has the project everyone has");
    assert!(errors(net.b()) > 0, "and is told");
    assert_eq!(net.room.seq(), 0);
}

#[test]
fn a_project_that_was_shared_before_can_be_shared_again() {
    let mut net = Net::pair();
    // B's ids come from B's range; the project B has now is one that was shared
    net.b().execute("markers.add", json!({})).unwrap();
    net.settle();
    let was_shared = (*net.b().project).clone();
    let highest = was_shared.max_id();
    assert!(highest >= doc::site_base(net.peers[1].site), "the project has an id from B's range");

    let mut again = Net { room: Room::new(None), peers: Vec::new() };
    let mut host = Session::default();
    host.execute("file.openDemoProject", json!({})).unwrap();
    host.project = std::sync::Arc::new(was_shared);
    again.add(host, "A", true);
    again.add(Session::default(), "B", false);
    assert!(again.peers.iter().all(|p| doc::site_base(p.site) > highest), "everyone's ids start above the ones the project has");
    again.agree();
}

#[test]
fn what_someone_held_is_free_while_they_are_away_and_theirs_when_they_are_back() {
    let mut net = Net::pair();
    let d = demo(net.a());
    select(net.b(), &[d.v2_clip]);
    net.settle();
    assert_eq!(net.a().collab_holder(d.v2_clip), Some(net.peers[1].site));
    net.cut(1, false);
    assert_eq!(net.a().collab_holder(d.v2_clip), None);
    net.back(1);
    assert_eq!(net.a().collab_holder(d.v2_clip), Some(net.peers[1].site), "B still has it selected");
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

/// Someone in the room, with no session behind them, who sends whatever they like.
fn intruder(net: &mut Net, patch: Value) {
    let (site, out) = net.room.join(serde_json::from_value(json!({"t": "hello", "name": "X", "version": filmcraft_engine::collab::VERSION})).unwrap()).unwrap();
    net.deliver(out);
    let out = net.room.handle(site, serde_json::from_value(json!({"t": "op", "id": 1, "patch": patch})).unwrap());
    net.deliver(out);
    net.settle();
}

#[test]
fn a_file_is_sent_only_by_whoever_brought_its_path_into_the_project() {
    let dir = std::env::temp_dir().join(format!("filmcraft-collab-test-private-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (voice, private) = (dir.join("voice.wav"), dir.join("private.wav"));
    wav(&voice);
    wav(&private);
    let (voice, private) = (voice.to_str().unwrap().to_string(), private.to_str().unwrap().to_string());

    let mut net = Net::pair();
    net.a().execute("file.import", json!({"paths": [voice]})).unwrap();
    net.settle();
    let sent: Vec<MediaJob> = net.peers[0].jobs.try_iter().collect();
    assert!(matches!(&sent[..], [MediaJob::Upload { path, .. }] if *path == voice), "{sent:?}");
    let item = net.a().project.items.values().find(|i| i.name == "voice.wav").unwrap().id.0;

    // someone else points that media item at a file that is on A's disk and was never in the project
    intruder(&mut net, json!([{"op": "set", "path": ["items", item.to_string(), "kind", "Media", "media", "File", "path"], "value": private}]));
    assert_eq!(shared(net.a())["items"][item.to_string()]["kind"]["Media"]["media"]["File"]["path"], json!(private), "the change did arrive");
    let asked: Vec<MediaJob> = net.peers.iter().flat_map(|p| p.jobs.try_iter()).collect();
    assert!(asked.iter().all(|job| !matches!(job, MediaJob::Upload { .. })), "nobody sends a file because someone else named it: {asked:?}");

    // and a media item someone else adds, then points elsewhere
    let extra = json!({"id": 777, "name": "x", "kind": shared(net.a())["items"][item.to_string()]["kind"].clone()});
    intruder(&mut net, json!([{"op": "set", "path": ["items", "777"], "value": extra}]));
    intruder(&mut net, json!([{"op": "set", "path": ["items", "777", "kind", "Media", "media", "File", "path"], "value": voice}]));
    let asked: Vec<MediaJob> = net.peers.iter().flat_map(|p| p.jobs.try_iter()).collect();
    assert!(asked.iter().all(|job| !matches!(job, MediaJob::Upload { .. })), "{asked:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_room_takes_only_the_version_of_whoever_opened_it() {
    // A opened the room and B is in it, both with this program
    let mut net = Net::pair();
    let hello = |version: Value| {
        let mut hello = json!({"t": "hello", "name": "X"});
        if !version.is_null() {
            hello["version"] = version;
        }
        serde_json::from_value(hello).unwrap()
    };
    let before = net.room.peers();
    for other in [json!("999.0.0"), json!(format!("{}-x", filmcraft_engine::collab::VERSION)), Value::Null] {
        let refused = net.room.join(hello(other.clone())).unwrap_err();
        // the person reads which version the project is shared from, to go and get it
        assert!(refused.contains(filmcraft_engine::collab::VERSION) && refused.contains("same version"), "{other}: {refused}");
    }
    assert_eq!(net.room.peers(), before, "nobody came in");
    assert!(net.room.join(hello(json!(filmcraft_engine::collab::VERSION))).is_ok());
    // what a refusal shows of the other end's version is one short word
    let refused = net.room.join(hello(json!(format!("9\n{}", "9".repeat(5_000))))).unwrap_err();
    assert!(refused.len() < 400 && !refused.contains('\n'), "{}", refused.len());
}

#[test]
fn the_room_passes_on_only_what_the_others_can_afford_to_show() {
    use filmcraft_collab::ServerMsg;
    use filmcraft_collab::room::{MAX_HELD, MAX_NAME, MAX_PRESENCE};
    let mut net = Net::pair();
    let long = format!("X\n{}", "x".repeat(10_000));
    let (site, out) =
        net.room.join(serde_json::from_value(json!({"t": "hello", "name": long, "version": filmcraft_engine::collab::VERSION})).unwrap()).unwrap();
    let names: Vec<&String> = out.iter().filter_map(|(_, msg)| if let ServerMsg::Peer { name, .. } = msg { Some(name) } else { None }).collect();
    assert!(matches!(&names[..], [name] if name.chars().count() == MAX_NAME && !name.contains('\n')), "{names:?}");

    let small = net.room.handle(site, serde_json::from_value(json!({"t": "presence", "data": {"playhead": 12}})).unwrap());
    assert_eq!(small.len(), 1);
    let huge = json!({"t": "presence", "data": {"drag": vec![0u8; MAX_PRESENCE]}});
    assert!(net.room.handle(site, serde_json::from_value(huge).unwrap()).is_empty(), "a presence nobody could draw is dropped");

    let ids: Vec<u64> = (1_000_000..1_000_000 + MAX_HELD as u64 + 50).collect();
    let out = net.room.handle(site, serde_json::from_value(json!({"t": "hold", "ids": ids})).unwrap());
    assert!(matches!(&out[..], [(_, ServerMsg::Held { ids, .. })] if ids.len() == MAX_HELD), "{}", out.len());
}

#[test]
fn a_media_announcement_counts_for_a_file_of_the_project_and_the_first_one_stands() {
    let dir = std::env::temp_dir().join(format!("filmcraft-collab-test-announce-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let voice = dir.join("voice.wav");
    wav(&voice);
    let voice = voice.to_str().unwrap().to_string();
    let mut net = Net::pair();
    net.a().execute("file.import", json!({"paths": [voice]})).unwrap();
    net.settle();
    net.peers.iter().for_each(|p| p.jobs.try_iter().for_each(drop));
    let (site, out) = net.room.join(serde_json::from_value(json!({"t": "hello", "name": "X", "version": filmcraft_engine::collab::VERSION})).unwrap()).unwrap();
    net.deliver(out);

    // a file the project does not name: nobody is told, so nobody fetches it
    let out = net.room.handle(site, serde_json::from_value(json!({"t": "media", "path": "/somewhere/else.wav", "key": "10-00", "size": 16})).unwrap());
    assert!(out.is_empty(), "{}", out.len());

    // the file's own announcement, then another one for the same path: the first stays
    net.peers[0].done.send(MediaDone::Uploaded { path: voice.clone(), key: "1f40-00".into(), size: 16044 }).unwrap();
    net.settle();
    assert_eq!(net.peers[1].jobs.try_recv().unwrap(), MediaJob::Download { path: voice.clone(), key: "1f40-00".into(), size: 16044 });
    let out = net.room.handle(site, serde_json::from_value(json!({"t": "media", "path": voice, "key": "10-00", "size": 16})).unwrap());
    net.deliver(out);
    net.settle();
    let asked: Vec<MediaJob> = net.peers.iter().flat_map(|p| p.jobs.try_iter()).collect();
    assert!(asked.is_empty(), "nobody fetches a second file for a path that has one: {asked:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}
