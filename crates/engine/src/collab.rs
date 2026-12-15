//! Live collaboration: the session's side of [`filmcraft_collab`].
//!
//! The session stays what it is: commands edit `Session::project` and push whole-project undo
//! snapshots. Collaboration watches the project from outside. After a command (and once per
//! frame) [`Session::collab_pump`] compares the project with the one last shared, sends the
//! difference to the room, and installs what the room sends back. Nothing here knows any command.
//!
//! Undo stays personal: a snapshot is brought up to date with the other people's changes before
//! it is restored ([`rebased`]), so Undo takes back one's own step and nothing of anyone else's.

use crate::{Event, Session};
pub use filmcraft_collab::invite::{self, Invite};
use filmcraft_collab::patch::apply;
use filmcraft_collab::{Client, ClientMsg, MediaInfo, Ordered, PeerInfo, Resume, ServerMsg, doc};
use filmcraft_project::{ClipId, ItemId, MediaRef, Project};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, TryRecvError};

/// The program's version, as a room compares it: everyone in a room runs the same one. The part after
/// `+` counts the changes to what a replica and a room say to each other, which a build between two
/// releases can make.
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "+collab2");

/// The connection to the room, as the host made it: one JSON line per message each way.
pub struct Link {
    /// Send a line; `false` when the host has given the connection up.
    pub send: Box<dyn FnMut(String) -> bool + Send>,
    /// What the room said and what became of the connection, in the order it happened. A host that
    /// gives the connection up drops its end.
    pub recv: Receiver<LinkEvent>,
    /// The host's file transfers with the room's media store (None: media is not shared).
    pub media: Option<MediaLink>,
}

/// The line a host sends when it has had nothing to send for a while, to learn that the connection
/// still works: the room answers [`pong_line`]. Neither is a message for the session.
pub fn ping_line() -> String {
    serde_json::to_string(&ClientMsg::Ping).unwrap_or_default()
}

pub fn pong_line() -> String {
    serde_json::to_string(&ServerMsg::Pong).unwrap_or_default()
}

/// `line` is the session's `Hello`: the first line of every connection.
pub fn is_hello(line: &str) -> bool {
    matches!(serde_json::from_str(line), Ok(ClientMsg::Hello { .. }))
}

pub enum LinkEvent {
    /// A message of the room.
    Line(String),
    /// The connection is gone and the host is trying to make another. Nothing sent is delivered
    /// until [`LinkEvent::Up`].
    Down,
    /// A new connection to the room is made: the next line sent is its first.
    Up,
}

/// Media files travel outside the engine: it says which file to send or fetch, the host does it
/// on its own threads and says how it went.
pub struct MediaLink {
    pub jobs: Sender<MediaJob>,
    pub done: Receiver<MediaDone>,
    /// Fetch every shared file from the store, even one that is at its path on this machine
    /// (two instances on one machine stand for two machines).
    pub always_fetch: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaJob {
    /// Put `file`, which the project names `path`, in the store.
    Upload { path: String, file: String },
    /// Fetch the file the project names `path` from the store.
    Download { path: String, key: String, size: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaDone {
    Uploaded {
        path: String,
        key: String,
        size: u64,
    },
    /// The file is at `file` on this machine.
    Downloaded {
        path: String,
        file: String,
    },
    Failed {
        path: String,
        why: String,
    },
}

enum State {
    /// `Hello` is sent. A host keeps the document it offered: what the room starts from.
    Joining {
        offered: Option<Value>,
    },
    Live(Client),
}

/// The connection of a replica that is in a room.
enum Online {
    Up,
    /// Gone. Edits go on and wait in the replica.
    Down,
    /// Made again, and `Hello` is sent with where the replica was. It offered `offered`, its document
    /// before its change number `from_op`, for a room that has none left.
    Asked {
        offered: Value,
        from_op: u64,
    },
}

pub struct Collab {
    link: Link,
    state: State,
    online: Online,
    name: String,
    /// The room's key, to say `Hello` again after a lost connection.
    key: Option<String>,
    /// The room this replica is in ([`ServerMsg::Welcome`]).
    room: u64,
    /// Where this person last said they are: told again to a room they come back to.
    said: Option<Value>,
    /// The `document_epoch` collaboration belongs to: opening another project ends it.
    epoch: u64,
    /// The project last compared with the shared document (held, so its address stays its own).
    seen: Arc<Project>,
    /// For each project that has been the session's: how many of the others' changes it contains.
    tags: HashMap<usize, usize>,
    peers: BTreeMap<u32, String>,
    presence: BTreeMap<u32, Value>,
    /// The clips each person holds (this one's included): nobody else may change them.
    held: BTreeMap<u32, BTreeSet<u64>>,
    /// The last change of this person's that was not applied, and how many there were.
    refused: Option<Refusal>,
    refusals: u64,
    /// The clips this session last asked the room to hold: its selection.
    asked: Vec<u64>,
    /// This person has done nothing for a while: what they have selected is not held (see [`Session::collab_rest`]).
    resting: bool,
    /// The media files in the room's store, by the path the project names them by.
    media: BTreeMap<String, MediaInfo>,
    /// Paths with a transfer asked for (or failed, or sent from here): not asked again.
    media_busy: BTreeSet<String>,
    /// The project the media files were last looked over for; `None` asks for a new look.
    media_seen: Option<Arc<Project>>,
    /// The media file paths this person brought into the project, by a change made here or in
    /// the project they opened the room with. Only those are ever read and sent to the room: a
    /// path that arrived in someone else's change names a file of theirs, whatever is at that
    /// path on this disk.
    media_mine: BTreeSet<String>,
}

/// A change of this person's that was not applied.
#[derive(Clone, Debug, PartialEq)]
pub struct Refusal {
    /// Counts up with every refusal: a new number is a new refusal.
    pub serial: u64,
    /// Who held the clip the change would have changed, and which clip, when that is why.
    pub by: Option<(u32, String)>,
    pub clip: Option<ClipId>,
}

fn address(p: &Arc<Project>) -> usize {
    Arc::as_ptr(p) as usize
}

impl Collab {
    fn send(&mut self, msg: &ClientMsg) -> Result<(), String> {
        // Nothing but `Hello` goes out while the connection is away or not answered yet. The changes
        // wait in the replica, and what is held and where this person is are said again once back.
        if !matches!(self.online, Online::Up) && !matches!(msg, ClientMsg::Hello { .. }) {
            return Ok(());
        }
        let line = serde_json::to_string(msg).map_err(|e| e.to_string())?;
        if (self.link.send)(line) { Ok(()) } else { Err("the connection to the room was lost".into()) }
    }

    /// The connection is gone; the host is making another.
    fn went_down(&mut self, s: &mut Session) -> Result<(), String> {
        if !matches!(self.state, State::Live(_)) {
            return Err("the connection to the room was lost".into());
        }
        if matches!(self.online, Online::Up) {
            let message = "Live collaboration: the connection is lost. Trying again; your changes are kept.".to_string();
            log::warn!("collaboration: the connection to the room is lost");
            s.log.push(crate::panels::Level::Warning, "collab", message.clone());
            s.events.push(Event::Toast { message, error: true });
        }
        self.online = Online::Down;
        // where the others were is no longer known
        self.presence.clear();
        Ok(())
    }

    /// A new connection is made: say who this is and where it was.
    fn came_up(&mut self) -> Result<(), String> {
        let State::Live(client) = &self.state else { return Ok(()) };
        let sites = self.peers.keys().copied().max().unwrap_or(0).max(client.site);
        let (offered, from_op, resume) = (client.visible().clone(), client.next_op(), Resume { room: self.room, seq: client.seq, sites });
        let hello = ClientMsg::Hello {
            name: self.name.clone(),
            key: self.key.clone(),
            version: Some(VERSION.to_string()),
            doc: Some(offered.clone()),
            resume: Some(resume),
        };
        self.online = Online::Asked { offered, from_op };
        self.send(&hello)
    }

    /// The room's answer to a replica that came back.
    fn back(
        &mut self,
        s: &mut Session,
        (site, seq, room): (u32, u64, u64),
        shared: Option<Value>,
        missed: Option<Vec<Ordered>>,
        (peers, held, media): (Vec<PeerInfo>, Vec<(u32, Vec<u64>)>, Vec<MediaInfo>),
    ) -> Result<(), String> {
        let Online::Asked { offered, from_op } = std::mem::replace(&mut self.online, Online::Up) else { return Ok(()) };
        let State::Live(client) = &mut self.state else { return Ok(()) };
        match (shared, missed) {
            // the room it was in, which kept what it missed
            (None, Some(missed)) => {
                client.caught_up(site, &missed)?;
                if client.seq != seq {
                    return Err("the room did not send every change that was missed".into());
                }
            }
            // a room that no longer has what was missed, or another room with a document of its own
            (Some(shared), _) => {
                doc::from_doc(&shared)?;
                client.starts_over(site, shared, seq);
                // which of the others' changes an undo step holds is no longer known: restoring one could take theirs back
                s.history.undo.clear();
                s.history.redo.clear();
                s.history.merge_key = None;
                self.tags.clear();
            }
            // a room nobody was left in: it started from the document offered
            (None, None) => {
                client.hosts(site, offered, from_op, seq);
            }
        }
        self.room = room;
        self.peers = peers.into_iter().map(|p| (p.site, p.name)).collect();
        self.held = held.into_iter().map(|(site, ids)| (site, ids.into_iter().collect())).collect();
        self.media = media.into_iter().map(|m| (m.path.clone(), m)).collect();
        self.presence.clear();
        // a transfer that failed while away is tried again, and a file this room's store lacks is sent
        self.media_busy.clear();
        self.media_seen = None;
        // this person is someone new to the room: ids come from the new site's range
        let base = doc::site_base(site);
        if s.project.next_id < base {
            Arc::make_mut(&mut s.project).next_id = base;
        }
        self.install(s)?;
        let State::Live(client) = &self.state else { return Ok(()) };
        let waiting = client.unordered();
        log::info!("collaboration: connected again as site {site}, {} change(s) to send", waiting.len());
        for msg in &waiting {
            self.send(msg)?;
        }
        self.asked.clear();
        if let Some(data) = self.said.clone() {
            self.send(&ClientMsg::Presence { data })?;
        }
        s.toast("Live collaboration: connected again");
        Ok(())
    }

    /// A project became the session's (called from `Session::bump`).
    /// One of this person's changes was not applied: kept for the interface to show, and logged.
    fn refuse(&mut self, by: Option<(u32, String)>, clip: Option<ClipId>, why: &str) {
        self.refusals += 1;
        log::warn!("collaboration: a change was not applied ({why})");
        self.refused = Some(Refusal { serial: self.refusals, by, clip });
    }

    pub(crate) fn note(&mut self, project: &Arc<Project>) {
        if let State::Live(client) = &self.state {
            self.tags.insert(address(project), client.foreign_len());
        }
    }

    fn pump(&mut self, s: &mut Session) -> Result<(), String> {
        if matches!(self.state, State::Live(_)) && s.document_epoch != self.epoch {
            return Err("another project was opened".into());
        }
        if !Arc::ptr_eq(&self.seen, &s.project)
            && let State::Live(client) = &mut self.state
        {
            let local = client.local(&doc::to_doc(&s.project)?);
            // `seen` holds everything the others did so far: a path it lacks came from this person
            let before = file_paths(&self.seen);
            self.media_mine.extend(file_paths(&s.project).into_iter().filter(|path| !before.contains(path)));
            self.seen = s.project.clone();
            self.tags.insert(address(&s.project), client.foreign_len());
            if let Some(msg) = &local.msg {
                self.send(msg)?;
            }
            if local.normalized {
                self.install(s)?;
            }
        }
        loop {
            let line = match self.link.recv.try_recv() {
                Ok(LinkEvent::Line(line)) => line,
                Ok(LinkEvent::Down) => {
                    self.went_down(s)?;
                    continue;
                }
                Ok(LinkEvent::Up) => {
                    self.came_up()?;
                    continue;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Err("the connection to the room was lost".into()),
            };
            let msg = serde_json::from_str(&line).map_err(|e| format!("unreadable message from the room: {e}"))?;
            self.receive(s, msg)?;
        }
        self.sync_holds(s)?;
        self.sync_media(s)?;
        if self.tags.len() > 4096 {
            let live: std::collections::HashSet<usize> =
                s.history.undo.iter().chain(&s.history.redo).map(|(_, p, _)| address(p)).chain([address(&s.project)]).collect();
            self.tags.retain(|at, _| live.contains(at));
        }
        Ok(())
    }

    fn receive(&mut self, s: &mut Session, msg: ServerMsg) -> Result<(), String> {
        match msg {
            ServerMsg::Welcome { site, seq, room, doc: shared, missed, peers, held, media } => {
                if matches!(self.online, Online::Asked { .. }) {
                    return self.back(s, (site, seq, room), shared, missed, (peers, held, media));
                }
                let State::Joining { offered } = &mut self.state else { return Ok(()) };
                self.room = room;
                let base = doc::site_base(site);
                let shared = match offered.take() {
                    // hosting: the room starts from what we offered; edits made since go out next
                    Some(offered) => {
                        let p = Arc::make_mut(&mut s.project);
                        p.next_id = p.next_id.max(base);
                        self.media_mine = file_paths(&s.project);
                        offered
                    }
                    None => {
                        let shared = shared.ok_or("the room sent no document")?;
                        let mut project = doc::from_doc(&shared)?;
                        project.next_id = base;
                        crate::commands::install_project(s, project, None, false);
                        if let Some(seq) = s.state.active_sequence {
                            s.events.push(Event::OpenSequence(seq));
                        }
                        self.epoch = s.document_epoch;
                        self.seen = s.project.clone();
                        shared
                    }
                };
                // every snapshot taken so far predates all of the others' changes
                self.tags = s.history.undo.iter().chain(&s.history.redo).map(|(_, p, _)| (address(p), 0)).collect();
                self.tags.insert(address(&self.seen), 0);
                self.peers = peers.into_iter().map(|p| (p.site, p.name)).collect();
                self.held = held.into_iter().map(|(site, ids)| (site, ids.into_iter().collect())).collect();
                self.media = media.into_iter().map(|m| (m.path.clone(), m)).collect();
                self.media_seen = None;
                self.state = State::Live(Client::new(site, shared, seq));
                s.toast(format!("Live collaboration: connected as {} ({} other people here)", self.name, self.peers.len()));
            }
            ServerMsg::Op { .. } | ServerMsg::Reject { .. } => {
                let State::Live(client) = &mut self.state else { return Ok(()) };
                let r = client.remote(&msg)?;
                if let Some(why) = r.rejected {
                    let message = format!("Someone else's change came first: yours was not applied ({why})");
                    s.log.push(crate::panels::Level::Warning, "collab", message.clone());
                    s.events.push(Event::Toast { message, error: true });
                    self.refuse(None, None, &why);
                }
                if r.changed {
                    self.install(s)?;
                }
            }
            ServerMsg::Peer { site, name, joined } => {
                s.toast(if joined { format!("{name} joined") } else { format!("{name} left") });
                if joined {
                    self.peers.insert(site, name);
                } else {
                    self.peers.remove(&site);
                    self.presence.remove(&site);
                }
            }
            ServerMsg::Presence { site, data } => {
                self.presence.insert(site, data);
            }
            ServerMsg::Held { site, ids } => {
                if ids.is_empty() {
                    self.held.remove(&site);
                } else {
                    self.held.insert(site, ids.into_iter().collect());
                }
            }
            ServerMsg::Media { path, key, size } => {
                self.media.entry(path.clone()).or_insert(MediaInfo { path, key, size });
                self.media_seen = None;
            }
            ServerMsg::Error { why } => return Err(why),
            ServerMsg::Pong => {}
        }
        Ok(())
    }

    /// The clips somebody else holds, each with who.
    fn held_by_others(&self) -> BTreeMap<u64, u32> {
        let State::Live(client) = &self.state else { return BTreeMap::new() };
        self.held.iter().filter(|(site, _)| **site != client.site).flat_map(|(site, ids)| ids.iter().map(|id| (*id, *site))).collect()
    }

    /// Holding follows the selection while its person works: what they select is theirs until they select
    /// something else or rest ([`Session::collab_rest`]), and what somebody else holds cannot be selected here.
    fn sync_holds(&mut self, s: &mut Session) -> Result<(), String> {
        if !matches!(self.state, State::Live(_)) {
            return Ok(());
        }
        let others = self.held_by_others();
        if let Some(site) = s.state.selection.iter().find_map(|c| others.get(&c.0)) {
            let who = self.peers.get(site).cloned().unwrap_or_else(|| "Someone else".into());
            s.state.selection.retain(|c| !others.contains_key(&c.0));
            // someone at rest did not just try to take it: they see it is no longer selected
            if !self.resting {
                s.toast(format!("{who} is working on that clip"));
            }
        }
        // A selection left where it was holds nothing: a clip that was moved stays selected, and would keep the
        // others away from it, and from what is around it, for as long as its person looks elsewhere.
        let mut mine: Vec<u64> = if self.resting { Vec::new() } else { s.state.selection.iter().map(|c| c.0).collect() };
        mine.sort_unstable();
        mine.dedup();
        if mine != self.asked {
            self.send(&ClientMsg::Hold { ids: mine.clone() })?;
            self.asked = mine;
        }
        Ok(())
    }

    /// Media files: hand the host what to send to the room's store and what to fetch from it, and
    /// take in what it finished.
    fn sync_media(&mut self, s: &mut Session) -> Result<(), String> {
        if !matches!(self.state, State::Live(_)) {
            return Ok(());
        }
        let mut finished = Vec::new();
        let Some(link) = &self.link.media else { return Ok(()) };
        while let Ok(done) = link.done.try_recv() {
            finished.push(done);
        }
        for done in finished {
            match done {
                // announced once the store has it: the others fetch only what is there
                MediaDone::Uploaded { path, key, size } => self.send(&ClientMsg::Media { path, key, size })?,
                MediaDone::Downloaded { path, file } => {
                    s.media.set_local(&path, file);
                    let items: Vec<ItemId> =
                        s.project.items.values().filter(|i| i.as_media().is_some_and(|m| file_path(&m.media) == Some(&path))).map(|i| i.id).collect();
                    items.into_iter().for_each(|id| s.media.remove(id));
                    crate::relink::refresh(s);
                    s.bump_view();
                }
                MediaDone::Failed { path, why } => {
                    let message = format!("Shared media {path}: {why}");
                    s.log.push(crate::panels::Level::Error, "collab", message.clone());
                    s.events.push(Event::Toast { message, error: true });
                }
            }
        }
        if self.media_seen.as_ref().is_some_and(|seen| Arc::ptr_eq(seen, &s.project)) {
            return Ok(());
        }
        self.media_seen = Some(s.project.clone());
        let Some(link) = &self.link.media else { return Ok(()) };
        let paths: BTreeSet<&String> = s.project.items.values().filter_map(|i| i.as_media()).filter_map(|m| file_path(&m.media)).collect();
        for path in paths {
            if self.media_busy.contains(path) {
                continue;
            }
            let here = s.media.follow(path).ok().filter(|file| s.services.file_size(file).is_ok());
            let job = match (self.media.get(path), here) {
                // in the store and (as far as this machine goes) not here
                (Some(info), here) if here.is_none() || (link.always_fetch && !s.media.has_local(path)) => {
                    MediaJob::Download { path: path.clone(), key: info.key.clone(), size: info.size }
                }
                (Some(info), Some(file)) => {
                    // A file is at that path here. The same one? If it is, there is nothing to do;
                    // if not, the shared one is fetched and shown in its place.
                    let same = crate::relink::identity_of(&*s.services, &file).is_ok_and(|i| format!("{:x}-{:016x}", i.size, i.fingerprint) == info.key);
                    if same {
                        self.media_busy.insert(path.clone());
                        continue;
                    }
                    MediaJob::Download { path: path.clone(), key: info.key.clone(), size: info.size }
                }
                (None, Some(file)) if self.media_mine.contains(path) => MediaJob::Upload { path: path.clone(), file },
                _ => continue,
            };
            self.media_busy.insert(path.clone());
            if link.jobs.send(job).is_err() {
                break;
            }
        }
        Ok(())
    }

    /// Make the shared document (with our unconfirmed changes on top) the session's project.
    /// Not an undo step: it is not this person's edit.
    fn install(&mut self, s: &mut Session) -> Result<(), String> {
        let State::Live(client) = &mut self.state else { return Ok(()) };
        let sound = doc::check(&s.project).is_ok();
        let fits = |c: &Client| doc::from_doc(c.visible()).ok().filter(|p| c.pending() == 0 || !sound || doc::check(p).is_ok());
        let mut project = match fits(client) {
            Some(p) => p,
            // our unconfirmed changes no longer fit what the others did: the room will refuse them too
            None if client.pending() > 0 => {
                client.abandon_pending();
                let message = "Someone else's change came first: yours was not applied".to_string();
                s.log.push(crate::panels::Level::Warning, "collab", message.clone());
                s.events.push(Event::Toast { message, error: true });
                let project = doc::from_doc(client.visible())?;
                // (the fields, not `refuse`: the client is borrowed from `self.state`)
                self.refusals += 1;
                log::warn!("collaboration: a change was not applied (it no longer fits what the others did)");
                self.refused = Some(Refusal { serial: self.refusals, by: None, clip: None });
                project
            }
            None => return Err("the shared document can no longer be read".into()),
        };
        project.next_id = s.project.next_id;
        project.saved_media_paths = s.project.saved_media_paths.clone();
        // Media the others brought in: paths from elsewhere are followed like a document's, and
        // what they removed leaves the pool.
        let added = project.items.iter().filter(|(id, _)| !s.project.items.contains_key(id)).filter_map(|(_, i)| i.as_media());
        let paths: Vec<String> = added
            .flat_map(|m| [Some(&m.media), m.proxy.as_ref()])
            .filter_map(|r| match r {
                Some(MediaRef::File { path }) => Some(path.clone()),
                _ => None,
            })
            .collect();
        let gone: Vec<_> = s.project.items.keys().filter(|id| !project.items.contains_key(id)).copied().collect();
        let media_changed = !paths.is_empty() || !gone.is_empty();
        s.media.add_stored_paths(paths, None);
        gone.into_iter().for_each(|id| s.media.remove(id));
        s.project = Arc::new(project);
        if media_changed {
            crate::relink::refresh(s);
        }
        s.fix_state();
        s.bump();
        self.seen = s.project.clone();
        self.tags.insert(address(&s.project), client.foreign_len());
        s.sync_persistence();
        s.previews.live.publish_project(s.project.clone());
        Ok(())
    }
}

/// Somebody else holds a clip: a command has to be checked against what they hold before it stands.
pub(crate) fn guards(s: &Session) -> bool {
    s.collab.as_ref().is_some_and(|c| !c.held_by_others().is_empty())
}

/// Why the change from `before` to the session's project cannot stand: it changes a clip somebody
/// else holds. The room asks the same question and would refuse the change, a moment later.
pub(crate) fn held_change(s: &mut Session, before: &Project) -> Option<String> {
    let collab = s.collab.as_ref()?;
    let others = collab.held_by_others();
    let ids: BTreeSet<u64> = others.keys().copied().collect();
    let (was, is) = (doc::to_doc(before).ok()?, doc::to_doc(&s.project).ok()?);
    let clip = filmcraft_collab::room::changed(&was, &is, &ids)?;
    let site = *others.get(&clip)?;
    let who = collab.peers.get(&site).cloned().unwrap_or_else(|| "Someone else".into());
    let why = format!("{who} is working on a clip this would change");
    s.collab.as_mut()?.refuse(Some((site, who)), Some(ClipId(clip)), &why);
    // told as the room's refusal is, for a caller that drops the command's error
    s.events.push(Event::Toast { message: why.clone(), error: true });
    Some(why)
}

/// `snapshot`, an undo or redo state about to be restored, with every change the other people
/// made since it was taken; ids keep counting from where the session is, so none is handed out twice.
pub(crate) fn rebased(s: &Session, snapshot: Arc<Project>) -> Arc<Project> {
    let Some(Collab { state: State::Live(client), tags, .. }) = &s.collab else { return snapshot };
    // a snapshot we know nothing about is restored as it is
    let missed = client.foreign_since(tags.get(&address(&snapshot)).copied().unwrap_or(usize::MAX));
    let mut out = snapshot.clone();
    if !missed.is_empty()
        && let Ok(mut shared) = doc::to_doc(&snapshot)
    {
        missed.iter().for_each(|patch| {
            apply(&mut shared, patch);
        });
        if let Ok(project) = doc::from_doc(&shared) {
            out = Arc::new(project);
        }
    }
    if out.next_id < s.project.next_id {
        Arc::make_mut(&mut out).next_id = s.project.next_id;
    }
    out
}

/// The files the media items of `project` name.
fn file_paths(project: &Project) -> BTreeSet<String> {
    project.items.values().filter_map(|i| i.as_media()).filter_map(|m| file_path(&m.media)).cloned().collect()
}

fn file_path(media: &MediaRef) -> Option<&String> {
    match media {
        MediaRef::File { path } => Some(path),
        _ => None,
    }
}

/// `collab.status`.
pub(crate) fn status(s: &Session) -> Value {
    let Some(c) = &s.collab else { return json!({"state": "off"}) };
    let peers: Vec<Value> = c.peers.iter().map(|(site, name)| json!({"site": site, "name": name, "presence": c.presence.get(site)})).collect();
    match &c.state {
        State::Joining { .. } => json!({"state": "joining", "name": c.name}),
        State::Live(client) => {
            let held: BTreeMap<String, &BTreeSet<u64>> = c.held.iter().map(|(site, ids)| (site.to_string(), ids)).collect();
            let media: Vec<Value> = c.media.values().map(|m| json!({"path": m.path, "key": m.key, "size": m.size, "local": s.media.local(&m.path)})).collect();
            // "reconnecting": in the room's document still, with no connection to the room for now
            let state = if matches!(c.online, Online::Up) { "live" } else { "reconnecting" };
            json!({"state": state, "name": c.name, "site": client.site, "seq": client.seq, "pending": client.pending(), "peers": peers, "held": held, "media": media})
        }
    }
}

impl Session {
    /// Start collaborating over `link`: `host` offers the open project to an empty room, otherwise
    /// the room's document replaces the open project once the room answers.
    pub fn collab_start(&mut self, link: Link, name: &str, key: Option<String>, host: bool) -> Result<(), String> {
        // A project that was shared before has ids from the ranges of the people who were in that room:
        // the room it opens now hands out ranges above them.
        let offered = if host { Some(doc::to_doc(&self.project)?) } else { None };
        let mut collab = Collab {
            link,
            state: State::Joining { offered: offered.clone() },
            online: Online::Up,
            name: name.to_string(),
            key: key.clone(),
            room: 0,
            said: None,
            epoch: self.document_epoch,
            seen: self.project.clone(),
            tags: HashMap::new(),
            peers: BTreeMap::new(),
            presence: BTreeMap::new(),
            held: BTreeMap::new(),
            refused: None,
            refusals: 0,
            asked: Vec::new(),
            resting: false,
            media: BTreeMap::new(),
            media_busy: BTreeSet::new(),
            media_seen: None,
            media_mine: BTreeSet::new(),
        };
        collab.send(&ClientMsg::Hello { name: name.to_string(), key, version: Some(VERSION.to_string()), doc: offered, resume: None })?;
        self.collab = Some(collab);
        Ok(())
    }

    /// Collaboration is on and the room has answered.
    pub fn collab_live(&self) -> bool {
        matches!(&self.collab, Some(Collab { state: State::Live(_), .. }))
    }

    /// The other people in the room: site, name and what they last said about where they are.
    pub fn collab_peers(&self) -> Vec<(u32, String, Option<Value>)> {
        let Some(c) = &self.collab else { return Vec::new() };
        c.peers.iter().map(|(site, name)| (*site, name.clone(), c.presence.get(site).cloned())).collect()
    }

    /// Who else holds `clip` (their site), if anyone: it cannot be changed from here.
    pub fn collab_holder(&self, clip: ClipId) -> Option<u32> {
        self.collab.as_ref().and_then(|c| c.held_by_others().get(&clip.0).copied())
    }

    /// The clips other people hold: clip, their site, their name.
    pub fn collab_held(&self) -> Vec<(ClipId, u32, String)> {
        let Some(c) = &self.collab else { return Vec::new() };
        c.held_by_others().into_iter().map(|(clip, site)| (ClipId(clip), site, c.peers.get(&site).cloned().unwrap_or_default())).collect()
    }

    /// The last change of this person's that was not applied, if any since the room was joined.
    pub fn collab_refusal(&self) -> Option<Refusal> {
        self.collab.as_ref().and_then(|c| c.refused.clone())
    }

    /// In a room or on the way into one.
    pub fn collab_on(&self) -> bool {
        self.collab.is_some()
    }

    pub fn collab_stop(&mut self) {
        self.collab = None;
    }

    /// Tell the others where this person is (playhead, selection, pointer). Not part of the project.
    pub fn collab_presence(&mut self, data: Value) {
        if let Some(c) = &mut self.collab
            && matches!(c.state, State::Live(_))
        {
            c.said = Some(data.clone());
            // a failure is the host giving the connection up: the next pump reports it
            let _ = c.send(&ClientMsg::Presence { data });
        }
    }

    /// Say whether this person is at rest: they have done nothing for a while. What they have selected is then
    /// free for the others, and theirs again when they go on, unless somebody took it meanwhile. A session nobody
    /// says this to is never at rest.
    pub fn collab_rest(&mut self, resting: bool) {
        if let Some(collab) = &mut self.collab {
            collab.resting = resting;
        }
    }

    /// In a shared project whose connection to the room is lost for now: edits go on here and are
    /// sent when it is back.
    pub fn collab_offline(&self) -> bool {
        matches!(&self.collab, Some(Collab { state: State::Live(_), online: Online::Down | Online::Asked { .. }, .. }))
    }

    /// Send what changed here, apply what changed elsewhere. Called after every command and once
    /// per frame; cheap when nothing happened.
    pub fn collab_pump(&mut self) {
        if self.exec_depth != 0 {
            return;
        }
        let Some(mut collab) = self.collab.take() else { return };
        match collab.pump(self) {
            Ok(()) => self.collab = Some(collab),
            Err(why) => {
                let message = format!("Live collaboration stopped: {why}");
                self.log.push(crate::panels::Level::Error, "collab", message.clone());
                self.events.push(Event::Toast { message, error: true });
            }
        }
    }
}
