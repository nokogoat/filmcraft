//! Live collaboration prototype (several people editing one project at once).
//!
//! The model follows RFC-0020 "Live collaboration" as far as a prototype needs: one **room** per
//! document puts every change in one order, and every replica applies the changes in that order.
//!
//! - [`patch`]: a change is a list of property-level operations on the project's serialized form,
//!   found by comparing the project before and after a command. Entities are addressed by their id,
//!   never by their position in a list.
//! - [`Client`]: one replica. It shows the confirmed document plus its own changes the room has
//!   not ordered yet, so local edits are instant and every replica ends on the same document.
//! - [`Room`]: the relay's state. It orders the changes, refuses one that would break the
//!   document (two clips on the same spot), and hands the document to whoever joins.
//!
//! Nothing here does I/O: hosts carry the [`wire`] messages as JSON lines over what they have.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable))]

pub mod client;
pub mod doc;
pub mod invite;
pub mod patch;
pub mod room;
pub mod wire;

pub use client::{Client, Local, Remote};
pub use invite::Invite;
pub use patch::{Op, Patch, Seg};
pub use room::{Room, To};
pub use wire::{ClientMsg, MediaInfo, Ordered, PeerInfo, Resume, ServerMsg};
