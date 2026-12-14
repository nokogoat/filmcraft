//! The room: the one place that puts a document's changes in order.

use crate::doc::check_doc;
use crate::patch::apply;
use crate::wire::{ClientMsg, MediaInfo, PeerInfo, ServerMsg};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Who a message goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum To {
    One(u32),
    All,
    Others(u32),
}

pub type Out = Vec<(To, ServerMsg)>;

#[derive(Default)]
pub struct Room {
    /// What a `Hello` must carry, when the relay was started with one.
    pub key: Option<String>,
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
        Self { key, ..Self::default() }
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
        let ClientMsg::Hello { name, key, version, doc } = hello else {
            return Err("the first message must be `hello`".into());
        };
        if self.key.is_some() && self.key != key {
            return Err("wrong room key".into());
        }
        let hosting = doc.is_some();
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
                self.doc = Some(doc);
                self.version = version;
            }
            (None, Some(_)) => {}
        }
        let name = shown_name(&name);
        self.last_site += 1;
        let site = self.last_site;
        let peers = self.peers.iter().map(|(site, name)| PeerInfo { site: *site, name: name.clone() }).collect();
        self.peers.insert(site, name.clone());
        let doc = if hosting { None } else { self.doc.clone() };
        let held = self.held.iter().map(|(site, ids)| (*site, ids.iter().copied().collect())).collect();
        let media = self.media.values().cloned().collect();
        let welcome = ServerMsg::Welcome { site, seq: self.seq, doc, peers, held, media };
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
