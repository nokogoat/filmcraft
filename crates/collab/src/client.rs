//! One replica of the shared document.

use crate::doc::LOCAL_KEYS;
use crate::patch::{Patch, apply, diff};
use crate::wire::{ClientMsg, Ordered, ServerMsg};
use serde_json::Value;
use std::collections::VecDeque;

/// A replica: the document as the room has ordered it so far (`confirmed`), this replica's changes
/// the room has not ordered yet (`pending`), and what the person sees (`visible`), which is always
/// `confirmed` with `pending` applied on top. A change of somebody else arrives under the pending
/// ones, which is the room's order: every replica ends on the same document.
pub struct Client {
    pub site: u32,
    /// The number of the last ordered change applied.
    pub seq: u64,
    confirmed: Value,
    visible: Value,
    pending: VecDeque<(u64, Patch)>,
    next_op: u64,
    /// Every change of the other sites, in order: what an undo snapshot taken earlier has missed.
    foreign: Vec<Patch>,
    /// The sites this replica had before it lost a connection and came back: their changes are its own.
    was: Vec<u32>,
}

/// What a local change produced.
#[derive(Debug, Default, PartialEq)]
pub struct Local {
    /// To send to the room (`None`: nothing shared changed).
    pub msg: Option<ClientMsg>,
    /// The patch does not rebuild the host's document exactly (a list came out in another order):
    /// the host installs [`Client::visible`] to stay on what everyone else will have.
    pub normalized: bool,
}

/// What a message of the room produced.
#[derive(Debug, Default, PartialEq)]
pub struct Remote {
    /// [`Client::visible`] changed: the host installs it.
    pub changed: bool,
    /// The room refused a change of ours (its reason).
    pub rejected: Option<String>,
}

impl Client {
    pub fn new(site: u32, doc: Value, seq: u64) -> Self {
        Self { site, seq, visible: doc.clone(), confirmed: doc, pending: VecDeque::new(), next_op: 1, foreign: Vec::new(), was: Vec::new() }
    }

    pub fn visible(&self) -> &Value {
        &self.visible
    }

    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    /// The number the next local change gets.
    pub fn next_op(&self) -> u64 {
        self.next_op
    }

    /// The changes the room has not ordered, as messages, oldest first: what a replica sends again
    /// when it is back in a room.
    pub fn unordered(&self) -> Vec<ClientMsg> {
        self.pending.iter().map(|(id, patch)| ClientMsg::Op { id: *id, patch: patch.clone() }).collect()
    }

    fn takes_site(&mut self, site: u32) {
        if site != self.site {
            self.was.push(self.site);
            self.site = site;
        }
    }

    /// Back in the room it was in, as `site`: `missed` is what the room ordered meanwhile. Its own
    /// changes among them (the room had them before the connection went) leave `pending`; the
    /// others stay, to be sent again. `Ok`: whether [`Self::visible`] changed.
    pub fn caught_up(&mut self, site: u32, missed: &[Ordered]) -> Result<bool, String> {
        self.takes_site(site);
        let mut changed = false;
        for op in missed {
            let ordered = ServerMsg::Op { seq: op.seq, site: op.site, id: op.id, patch: op.patch.clone() };
            changed |= self.remote(&ordered)?.changed;
        }
        Ok(changed)
    }

    /// Back in a room that no longer has what this replica missed, or in another room: its
    /// document is `doc`, at `seq`. The pending changes stay on top, to be sent again; which of
    /// the others' changes `doc` holds is no longer known ([`Self::foreign_len`] starts over).
    pub fn starts_over(&mut self, site: u32, doc: Value, seq: u64) -> bool {
        self.takes_site(site);
        self.confirmed = doc;
        self.seq = seq;
        self.foreign.clear();
        self.rebuild()
    }

    /// The room started from the document this replica offered (`offered`, made before its change
    /// number `from_op`): that is the confirmed document, and only later changes are still pending.
    pub fn hosts(&mut self, site: u32, offered: Value, from_op: u64, seq: u64) -> bool {
        self.takes_site(site);
        self.confirmed = offered;
        self.seq = seq;
        self.pending.retain(|(id, _)| *id >= from_op);
        self.rebuild()
    }

    /// The other sites' changes from the `from`-th on (see [`Self::foreign_len`]).
    pub fn foreign_since(&self, from: usize) -> &[Patch] {
        self.foreign.get(from..).unwrap_or(&[])
    }

    pub fn foreign_len(&self) -> usize {
        self.foreign.len()
    }

    /// The host's document is now `now`.
    pub fn local(&mut self, now: &Value) -> Local {
        let patch = diff(&self.visible, now, LOCAL_KEYS);
        if patch.is_empty() {
            return Local::default();
        }
        apply(&mut self.visible, &patch);
        let normalized = !diff(&self.visible, now, LOCAL_KEYS).is_empty();
        let id = self.next_op;
        self.next_op += 1;
        self.pending.push_back((id, patch.clone()));
        Local { msg: Some(ClientMsg::Op { id, patch }), normalized }
    }

    /// A message from the room. `Err` means this replica can no longer follow (a gap in the order).
    pub fn remote(&mut self, msg: &ServerMsg) -> Result<Remote, String> {
        match msg {
            ServerMsg::Op { seq, site, id, patch } => {
                if *seq != self.seq + 1 {
                    return Err(format!("change {seq} arrived after change {}", self.seq));
                }
                self.seq = *seq;
                apply(&mut self.confirmed, patch);
                let mine = *site == self.site || self.was.contains(site);
                // Our oldest pending change, ordered: `confirmed` caught up with what we show.
                if mine && self.pending.front().is_some_and(|(p, _)| p == id) {
                    self.pending.pop_front();
                    return Ok(Remote::default());
                }
                if mine {
                    self.pending.retain(|(p, _)| p != id);
                } else {
                    self.foreign.push(patch.clone());
                }
                Ok(Remote { changed: self.rebuild(), rejected: None })
            }
            ServerMsg::Reject { id, why } => {
                self.pending.retain(|(p, _)| p != id);
                Ok(Remote { changed: self.rebuild(), rejected: Some(why.clone()) })
            }
            _ => Ok(Remote::default()),
        }
    }

    /// Give up the changes the room has not ordered yet (they no longer fit the document).
    pub fn abandon_pending(&mut self) -> bool {
        self.pending.clear();
        self.rebuild()
    }

    /// `visible` = `confirmed` + `pending`; whether it changed.
    fn rebuild(&mut self) -> bool {
        let mut next = self.confirmed.clone();
        for (_, patch) in &self.pending {
            apply(&mut next, patch);
        }
        // a replica's own keys are not part of the shared document
        if let (Value::Object(next), Value::Object(old)) = (&mut next, &self.visible) {
            for key in LOCAL_KEYS {
                match old.get(*key) {
                    Some(v) => next.insert((*key).to_string(), v.clone()),
                    None => next.remove(*key),
                };
            }
        }
        let changed = next != self.visible;
        self.visible = next;
        changed
    }
}
