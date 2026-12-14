//! The room: the one place that puts a document's changes in order.

use crate::doc::check_doc;
use crate::patch::apply;
use crate::wire::{ClientMsg, MediaInfo, Ordered, PeerInfo, ServerMsg};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Who a message goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum To {
    One(u32),
    All,
    Others(u32),
}

pub type Out = Vec<(To, ServerMsg)>;

pub struct Room {
    /// What a `Hello` must carry, when the relay was started with one.
    pub key: Option<String>,
    /// Tells this room from one opened later at the same address: a replica that comes back is
    /// sent the changes it missed only by the room it was in.
    id: u64,
    /// The program version of whoever opened the room: the one everybody in it runs.
    version: Option<String>,
    doc: Option<Value>,
    /// The document passes its structural rules; one that never did is not held to them.
    sound: bool,
    seq: u64,
    last_site: u32,
    peers: BTreeMap<u32, String>,
    /// The entities each person holds: nobody else may change them.
    held: BTreeMap<u32, BTreeSet<u64>>,
    /// The media files in the store, by the path the project names them by.
    media: BTreeMap<String, MediaInfo>,
    /// The latest changes, in order, for whoever lost the connection and comes back; each with the
    /// size of its text.
    log: VecDeque<(Ordered, usize)>,
    log_bytes: usize,
    remembers: usize,
}

/// The most changes a room keeps for whoever comes back, and the most text they take together. A replica that
/// missed more is sent the whole document.
pub const MAX_LOG: usize = 4096;
pub const MAX_LOG_BYTES: usize = 16 << 20;

/// No room hands out a site this high.
const MAX_SITE: u32 = 1 << 24;

/// A room that starts again from the document of someone who comes back skips this many sites past the
/// ones they know of: people may have joined the room before after they lost it, and made ids there.
const UNSEEN_SITES: u32 = 64;

/// The highest site whose id range `doc` uses: an entity's `id`, the `next_id` counter, or a key that is a number.
/// A room that starts from a document people already worked on hands out sites above it, so nobody is given
/// a range some of whose ids are taken.
fn highest_site(doc: &Value) -> u32 {
    // a number too large to be an id of anyone's range (a key that is a time, say) is not one
    let site = |id: u64| u32::try_from(id >> crate::doc::SITE_SHIFT).ok().filter(|site| *site < MAX_SITE).unwrap_or(0);
    match doc {
        Value::Array(list) => list.iter().map(highest_site).max().unwrap_or(0),
        Value::Object(map) => {
            let own = map.iter().filter_map(|(key, v)| {
                let named = matches!(key.as_str(), "id" | "next_id").then(|| v.as_u64()).flatten();
                named.or_else(|| key.parse::<u64>().ok()).map(site)
            });
            own.chain(map.values().map(highest_site)).max().unwrap_or(0)
        }
        _ => 0,
    }
}

/// The longest name a person is shown by to the others.
pub const MAX_NAME: usize = 64;
/// The largest presence (its JSON text) the room passes on: it is redrawn on every frame of everyone else's window.
pub const MAX_PRESENCE: usize = 64 << 10;
/// The most entities one person holds at once.
pub const MAX_HELD: usize = 1 << 16;

/// A version as a refusal shows it: it comes from the other end, so one short word of it.
fn shown_version(version: Option<&str>) -> String {
    let shown: String = version.unwrap_or_default().chars().filter(|c| c.is_ascii_graphic()).take(32).collect();
    if shown.is_empty() { "of an unknown version".into() } else { shown }
}

/// A name as the others see it: one short line.
fn shown_name(name: &str) -> String {
    let name: String = name.chars().filter(|c| !c.is_control()).take(MAX_NAME).collect();
    if name.trim().is_empty() { "?".to_string() } else { name }
}

/// A relay bound to `bind` is reachable from other machines: it needs a room key.
pub fn open_to_others(bind: &str) -> bool {
    match bind.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>() {
        Ok(ip) => !ip.is_loopback(),
        Err(_) => bind != "localhost",
    }
}

/// `doc` has a media item whose file is `path`.
fn names_media(doc: &Value, path: &str) -> bool {
    let Some(items) = doc.get("items").and_then(Value::as_object) else { return false };
    items.values().any(|item| item.pointer("/kind/Media/media/File/path").and_then(Value::as_str) == Some(path))
}

/// The keys a store accepts: short, and nothing a file name could misread.
pub fn media_key_ok(key: &str) -> bool {
    !key.is_empty() && key.len() <= 64 && key.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

/// The values of the entities `ids` in `doc`: every element of a list that carries one of the ids.
fn entities<'a>(doc: &'a Value, ids: &BTreeSet<u64>, out: &mut BTreeMap<u64, &'a Value>) {
    match doc {
        Value::Array(list) => {
            for e in list {
                if let Some(id) = e.get("id").and_then(Value::as_u64).filter(|id| ids.contains(id)) {
                    out.insert(id, e);
                }
                entities(e, ids, out);
            }
        }
        Value::Object(map) => map.values().for_each(|v| entities(v, ids, out)),
        _ => {}
    }
}

/// The first of `ids` that is not the same in `before` and `after` (changed or gone). The room refuses a change
/// that does this to what somebody else holds; a replica asks the same question before it sends one.
pub fn changed(before: &Value, after: &Value, ids: &BTreeSet<u64>) -> Option<u64> {
    if ids.is_empty() {
        return None;
    }
    let (mut was, mut is) = (BTreeMap::new(), BTreeMap::new());
    entities(before, ids, &mut was);
    entities(after, ids, &mut is);
    was.iter().find(|(id, v)| is.get(*id) != Some(*v)).map(|(id, _)| *id)
}

impl Room {
    pub fn new(key: Option<String>) -> Self {
        use std::hash::{BuildHasher, Hasher};
        // the standard library seeds every `RandomState` from the system's random source
        let id = std::collections::hash_map::RandomState::new().build_hasher().finish();
        Self {
            key,
            id,
            version: None,
            doc: None,
            sound: false,
            seq: 0,
            last_site: 0,
            peers: BTreeMap::new(),
            held: BTreeMap::new(),
            media: BTreeMap::new(),
            log: VecDeque::new(),
            log_bytes: 0,
            remembers: MAX_LOG,
        }
    }

    /// What tells this room from another one (see [`ServerMsg::Welcome`]).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Keep at most `changes` for whoever comes back (never more than [`MAX_LOG`]).
    pub fn remember(&mut self, changes: usize) {
        self.remembers = changes.min(MAX_LOG);
        self.trim_log();
    }

    fn trim_log(&mut self) {
        while self.log.len() > self.remembers || self.log_bytes > MAX_LOG_BYTES {
            let Some((_, bytes)) = self.log.pop_front() else { break };
            self.log_bytes -= bytes;
        }
    }

    /// The changes ordered after `seq`, when the room still has every one of them.
    fn since(&self, seq: u64) -> Option<Vec<Ordered>> {
        let first = self.log.front().map_or(self.seq + 1, |(op, _)| op.seq);
        (seq <= self.seq && first <= seq + 1).then(|| self.log.iter().filter(|(op, _)| op.seq > seq).map(|(op, _)| op.clone()).collect())
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    pub fn doc(&self) -> Option<&Value> {
        self.doc.as_ref()
    }

    pub fn peers(&self) -> usize {
        self.peers.len()
    }

    /// A connection's first message. `Ok`: its site and what to send; `Err`: why it is refused.
    pub fn join(&mut self, hello: ClientMsg) -> Result<(u32, Out), String> {
        let ClientMsg::Hello { name, key, version, doc, resume } = hello else {
            return Err("the first message must be `hello`".into());
        };
        if self.key.is_some() && self.key != key {
            return Err("wrong room key".into());
        }
        // Whoever opens a room that everyone has left starts it again from their document: what was left
        // in it has nobody to speak for it.
        if doc.is_some() && resume.is_none() && self.doc.is_some() && self.peers.is_empty() {
            *self = Self { remembers: self.remembers, ..Self::new(self.key.take()) };
        }
        // A replica that comes back offers its document for a room that has none left; a room that has one keeps it.
        let hosting = doc.is_some() && (resume.is_none() || self.doc.is_none());
        let doc = doc.filter(|_| hosting);
        // Said to someone who has the key only. A change one version makes can be one another
        // version does not know, and the projects would drift apart without anyone seeing it.
        if !hosting && self.doc.is_some() && self.version != version {
            return Err(format!(
                "This project is shared from FilmCraft {}, and you have FilmCraft {}. Everyone in a shared project needs the same version.",
                shown_version(self.version.as_deref()),
                shown_version(version.as_deref())
            ));
        }
        match (doc, &self.doc) {
            (Some(_), Some(_)) => return Err("this room already has a document: join it instead of hosting".into()),
            (None, None) => return Err("this room has no document yet: someone has to host one first".into()),
            (Some(doc), None) => {
                crate::doc::from_doc(&doc).map_err(|e| format!("the offered document is not a project: {e}"))?;
                self.sound = check_doc(&doc).is_ok();
                self.last_site = self.last_site.max(highest_site(&doc));
                if let Some(was) = &resume {
                    self.last_site = self.last_site.max(was.sites.min(MAX_SITE)).saturating_add(UNSEEN_SITES);
                }
                self.doc = Some(doc);
                self.version = version;
            }
            (None, Some(_)) => {}
        }
        let name = shown_name(&name);
        if let Some(was) = &resume {
            self.last_site = self.last_site.max(was.sites.min(MAX_SITE));
        }
        if self.last_site + 1 >= MAX_SITE {
            return Err("this room has had too many people in it".into());
        }
        self.last_site += 1;
        let site = self.last_site;
        let peers = self.peers.iter().map(|(site, name)| PeerInfo { site: *site, name: name.clone() }).collect();
        self.peers.insert(site, name.clone());
        // who comes back to the room they were in is sent what they missed, when the room still has all of it
        let missed = resume.filter(|r| !hosting && r.room == self.id).and_then(|r| self.since(r.seq));
        let doc = if hosting || missed.is_some() { None } else { self.doc.clone() };
        let held = self.held.iter().map(|(site, ids)| (*site, ids.iter().copied().collect())).collect();
        let media = self.media.values().cloned().collect();
        let welcome = ServerMsg::Welcome { site, seq: self.seq, room: self.id, doc, missed, peers, held, media };
        Ok((site, vec![(To::One(site), welcome), (To::Others(site), ServerMsg::Peer { site, name, joined: true })]))
    }

    pub fn handle(&mut self, site: u32, msg: ClientMsg) -> Out {
        match msg {
            ClientMsg::Op { id, patch } => {
                let Some(doc) = &self.doc else { return vec![(To::One(site), ServerMsg::Error { why: "no document".into() })] };
                let mut next = doc.clone();
                apply(&mut next, &patch);
                // what somebody else holds stays as it is
                if let Some(clip) = changed(doc, &next, &self.held_by_others(site)) {
                    let holder = self.held.iter().find(|(_, ids)| ids.contains(&clip)).and_then(|(s, _)| self.peers.get(s));
                    let why = format!("{} is working on a clip this would change", holder.map_or("someone", String::as_str));
                    return vec![(To::One(site), ServerMsg::Reject { id, why })];
                }
                match check_doc(&next) {
                    Err(why) if self.sound || crate::doc::from_doc(&next).is_err() => vec![(To::One(site), ServerMsg::Reject { id, why })],
                    _ => {
                        self.doc = Some(next);
                        self.seq += 1;
                        let bytes = serde_json::to_string(&patch).map_or(0, |text| text.len());
                        self.log.push_back((Ordered { seq: self.seq, site, id, patch: patch.clone() }, bytes));
                        self.log_bytes += bytes;
                        self.trim_log();
                        vec![(To::All, ServerMsg::Op { seq: self.seq, site, id, patch })]
                    }
                }
            }
            ClientMsg::Presence { data } => {
                // an oversized one is dropped: the others keep the last they were told
                if serde_json::to_string(&data).map_or(true, |text| text.len() > MAX_PRESENCE) {
                    return Vec::new();
                }
                vec![(To::Others(site), ServerMsg::Presence { site, data })]
            }
            ClientMsg::Hold { ids } => {
                let taken = self.held_by_others(site);
                let granted: BTreeSet<u64> = ids.into_iter().filter(|id| !taken.contains(id)).take(MAX_HELD).collect();
                let ids = granted.iter().copied().collect();
                if granted.is_empty() {
                    self.held.remove(&site);
                } else {
                    self.held.insert(site, granted);
                }
                vec![(To::All, ServerMsg::Held { site, ids })]
            }
            ClientMsg::Media { path, key, size } => {
                if !media_key_ok(&key) {
                    return vec![(To::One(site), ServerMsg::Error { why: "bad media key".into() })];
                }
                // Only a file the project names is announced, and the first announcement stands: the
                // others fetch what is announced without being asked.
                if !self.doc.as_ref().is_some_and(|doc| names_media(doc, &path)) {
                    return Vec::new();
                }
                let known = self.media.entry(path.clone()).or_insert(MediaInfo { path, key, size }).clone();
                vec![(To::All, ServerMsg::Media { path: known.path, key: known.key, size: known.size })]
            }
            ClientMsg::Ping => vec![(To::One(site), ServerMsg::Pong)],
            ClientMsg::Hello { .. } => vec![(To::One(site), ServerMsg::Error { why: "already joined".into() })],
        }
    }

    pub fn leave(&mut self, site: u32) -> Out {
        let Some(name) = self.peers.remove(&site) else { return Vec::new() };
        let mut out = vec![(To::Others(site), ServerMsg::Peer { site, name, joined: false })];
        // what they held is free again
        if self.held.remove(&site).is_some() {
            out.push((To::Others(site), ServerMsg::Held { site, ids: Vec::new() }));
        }
        out
    }

    fn held_by_others(&self, site: u32) -> BTreeSet<u64> {
        self.held.iter().filter(|(s, _)| **s != site).flat_map(|(_, ids)| ids.iter().copied()).collect()
    }
}
