//! The messages between a replica and the room, one JSON object per line.

use crate::patch::Patch;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum ClientMsg {
    /// First message. `doc` is offered by whoever opens the room and left out by whoever joins it.
    /// `version` is the program's: the room takes only people who run the version of whoever
    /// opened it, because two versions do not read a project the same way.
    Hello {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        doc: Option<Value>,
        /// Sent by a replica that was in a room and lost its connection: where it was. It offers its
        /// document too, for a room that has none left.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume: Option<Resume>,
    },
    /// Nothing to say: the connection is alive. The room answers [`ServerMsg::Pong`].
    Ping,
    /// A local change; `id` is the sender's own counter, echoed back in the ordered [`ServerMsg::Op`].
    Op { id: u64, patch: Patch },
    /// Where this person is (playhead, selection, pointer): passed on to the others, never stored.
    Presence { data: Value },
    /// The entities (clips) this person is working on, all of them: the room keeps for them the
    /// ones nobody else holds and tells everyone ([`ServerMsg::Held`]). An empty list lets go.
    Hold { ids: Vec<u64> },
    /// A media file of the project is in the room's store under `key`, for whoever lacks it.
    Media { path: String, key: String, size: u64 },
}

/// Where a replica was when it lost its connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resume {
    /// The room it was in ([`ServerMsg::Welcome`]'s `room`).
    pub room: u64,
    /// The last ordered change it applied.
    pub seq: u64,
    /// The highest site it saw there, its own included: a room that starts again hands out sites
    /// above it, so nobody is given the id range of someone who was in the room before.
    #[serde(default)]
    pub sites: u32,
}

/// A change in the room's order: [`ServerMsg::Op`] as a room keeps it for whoever comes back.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ordered {
    pub seq: u64,
    pub site: u32,
    pub id: u64,
    pub patch: Patch,
}

/// A media file the room's store holds: the path the project names it by, and its key there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaInfo {
    pub path: String,
    pub key: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerInfo {
    pub site: u32,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum ServerMsg {
    /// The answer to `Hello`: the replica's site, the room's position and, for a joiner, the document.
    Welcome {
        site: u32,
        seq: u64,
        /// This room, told apart from one opened later at the same address.
        #[serde(default)]
        room: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        doc: Option<Value>,
        /// For a replica that came back to the room it was in: the changes ordered since it left,
        /// in place of the document. Without `doc` and without `missed`, the room started from the
        /// document the replica offered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        missed: Option<Vec<Ordered>>,
        peers: Vec<PeerInfo>,
        /// What each person holds right now.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        held: Vec<(u32, Vec<u64>)>,
        /// The media files in the room's store.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        media: Vec<MediaInfo>,
    },
    /// A change in the room's order, sent to everyone including its author.
    Op {
        seq: u64,
        site: u32,
        id: u64,
        patch: Patch,
    },
    /// The room refused the sender's change `id`; nobody else saw it.
    Reject {
        id: u64,
        why: String,
    },
    Peer {
        site: u32,
        name: String,
        joined: bool,
    },
    Presence {
        site: u32,
        data: Value,
    },
    /// What `site` holds now (all of it), sent to everyone including `site`.
    Held {
        site: u32,
        ids: Vec<u64>,
    },
    Media {
        path: String,
        key: String,
        size: u64,
    },
    Error {
        why: String,
    },
    /// The answer to [`ClientMsg::Ping`].
    Pong,
}
