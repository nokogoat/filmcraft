//! Patches and replicas on plain documents (the engine's tests cover real projects).

use filmcraft_collab::patch::{apply, diff};
use filmcraft_collab::{Client, ClientMsg, Op, Ordered, ServerMsg};
use serde_json::{Value, json};

fn doc() -> Value {
    json!({
        "name": "cut",
        "next_id": 100,
        "tracks": [
            {"id": 1, "name": "V1", "items": [
                {"id": 10, "start": 0, "duration": 5, "effects": [{"effect": "blur", "amount": 1}]},
                {"id": 11, "start": 5, "duration": 5, "effects": []},
                {"id": 12, "start": 20, "duration": 5, "effects": []}
            ]},
            {"id": 2, "name": "A1", "items": []}
        ]
    })
}

fn item(d: &mut Value, track: usize, at: usize) -> &mut Value {
    &mut d["tracks"][track]["items"][at]
}

fn patched(mut d: Value, patch: &[Op]) -> Value {
    apply(&mut d, patch);
    d
}

#[test]
fn a_patch_rebuilds_the_changed_document() {
    let a = doc();
    let mut b = doc();
    // move the first clip past the others (the list's order changes), retitle, add and remove
    item(&mut b, 0, 0)["start"] = json!(40);
    let moved = b["tracks"][0]["items"].as_array_mut().unwrap().remove(0);
    b["tracks"][0]["items"].as_array_mut().unwrap().push(moved);
    b["tracks"][0]["items"].as_array_mut().unwrap().remove(0);
    b["tracks"][1]["items"] = json!([{"id": 30, "start": 3, "duration": 2, "effects": []}]);
    b["name"] = json!("cut 2");
    b["tracks"].as_array_mut().unwrap().reverse();

    let patch = diff(&a, &b, &[]);
    assert_eq!(patched(a, &patch), b);
}

#[test]
fn a_replica_keeps_its_own_id_counter() {
    let mut b = doc();
    b["next_id"] = json!(999);
    assert!(diff(&doc(), &b, &["next_id"]).is_empty());
}

#[test]
fn changes_to_different_clips_of_one_track_both_survive_in_either_order() {
    let base = doc();
    let (mut a, mut b) = (doc(), doc());
    item(&mut a, 0, 1)["start"] = json!(8);
    item(&mut b, 0, 2)["duration"] = json!(9);
    let (pa, pb) = (diff(&base, &a, &[]), diff(&base, &b, &[]));

    let ab = patched(patched(base.clone(), &pa), &pb);
    let ba = patched(patched(base, &pb), &pa);
    assert_eq!(ab, ba);
    assert_eq!(ab["tracks"][0]["items"][1]["start"], 8);
    assert_eq!(ab["tracks"][0]["items"][2]["duration"], 9);
}

#[test]
fn a_change_to_a_clip_someone_removed_is_dropped_not_recreated() {
    let base = doc();
    let (mut a, mut b) = (doc(), doc());
    a["tracks"][0]["items"].as_array_mut().unwrap().remove(1);
    item(&mut b, 0, 1)["start"] = json!(9);
    let merged = patched(patched(base.clone(), &diff(&base, &a, &[])), &diff(&base, &b, &[]));
    assert_eq!(merged, a);
}

#[test]
fn a_moved_clip_needs_no_order_of_its_own() {
    let base = doc();
    let mut a = doc();
    // as the engine leaves it: the clip moved to the end is listed last
    item(&mut a, 0, 0)["start"] = json!(30);
    let moved = a["tracks"][0]["items"].as_array_mut().unwrap().remove(0);
    a["tracks"][0]["items"].as_array_mut().unwrap().push(moved);
    let patch = diff(&base, &a, &[]);
    assert!(patch.iter().all(|op| matches!(op, Op::Set { .. })), "{patch:?}");
    assert_eq!(patch.len(), 1, "only the start travels: {patch:?}");
    assert_eq!(patched(base, &patch), a);
}

/// Two replicas and the room's order, by hand: each `step` delivers ordered changes to both.
struct Pair {
    a: Client,
    b: Client,
    seq: u64,
}

impl Pair {
    fn new() -> Self {
        Self { a: Client::new(1, doc(), 0), b: Client::new(2, doc(), 0), seq: 0 }
    }
    fn order(&mut self, site: u32, msg: ClientMsg) {
        let ClientMsg::Op { id, patch } = msg else { panic!("not a change") };
        self.seq += 1;
        let ordered = ServerMsg::Op { seq: self.seq, site, id, patch };
        self.a.remote(&ordered).unwrap();
        self.b.remote(&ordered).unwrap();
    }
}

#[test]
fn replicas_that_change_the_same_value_at_once_end_on_the_later_one() {
    let mut p = Pair::new();
    let (mut da, mut db) = (doc(), doc());
    item(&mut da, 0, 0)["duration"] = json!(3);
    item(&mut db, 0, 0)["duration"] = json!(4);
    let ma = p.a.local(&da).msg.unwrap();
    let mb = p.b.local(&db).msg.unwrap();
    // each sees its own value at once
    assert_eq!(p.a.visible()["tracks"][0]["items"][0]["duration"], 3);
    assert_eq!(p.b.visible()["tracks"][0]["items"][0]["duration"], 4);

    p.order(2, mb);
    // b's change is ordered first, a's own is still on top of it for a
    assert_eq!(p.a.visible()["tracks"][0]["items"][0]["duration"], 3);
    p.order(1, ma);
    assert_eq!(p.a.visible(), p.b.visible());
    assert_eq!(p.b.visible()["tracks"][0]["items"][0]["duration"], 3);
    assert_eq!((p.a.pending(), p.b.pending()), (0, 0));
}

#[test]
fn a_refused_change_leaves_the_replica_on_the_confirmed_document() {
    let mut p = Pair::new();
    let mut da = doc();
    item(&mut da, 0, 1)["start"] = json!(2);
    let ClientMsg::Op { id, .. } = p.a.local(&da).msg.unwrap() else { panic!() };
    let r = p.a.remote(&ServerMsg::Reject { id, why: "overlap".into() }).unwrap();
    assert!(r.changed);
    assert_eq!(p.a.visible(), p.b.visible());
}

#[test]
fn a_replica_that_misses_a_change_stops_following() {
    let mut p = Pair::new();
    assert!(p.a.remote(&ServerMsg::Op { seq: 2, site: 2, id: 1, patch: vec![] }).is_err());
}

#[test]
fn a_replica_that_comes_back_sends_again_only_what_the_room_never_had() {
    let mut a = Client::new(1, doc(), 0);
    let (mut first, mut both) = (doc(), doc());
    item(&mut first, 0, 0)["duration"] = json!(3);
    item(&mut both, 0, 0)["duration"] = json!(3);
    item(&mut both, 0, 2)["start"] = json!(30);
    let ClientMsg::Op { id, patch } = a.local(&first).msg.unwrap() else { panic!() };
    let second = a.local(&both).msg.unwrap();
    // The connection goes. The room had the first change and ordered it, then one of somebody else's.
    let mut theirs = doc();
    item(&mut theirs, 0, 1)["duration"] = json!(1);
    let missed = [Ordered { seq: 1, site: 1, id, patch }, Ordered { seq: 2, site: 2, id: 1, patch: diff(&doc(), &theirs, &[]) }];
    // back in the room, as someone new to it
    assert!(a.caught_up(7, &missed).unwrap());
    assert_eq!((a.site, a.seq), (7, 2));
    assert_eq!(a.unordered(), vec![second], "the change the room ordered under the old site is not sent again");
    let mut all = both;
    item(&mut all, 0, 1)["duration"] = json!(1);
    assert_eq!(a.visible(), &all);
    // a gap in what the room sends is not followed
    assert!(Client::new(1, doc(), 0).caught_up(7, &missed[1..]).is_err());
}

#[test]
fn messages_survive_their_json_line() {
    let mut b = doc();
    item(&mut b, 0, 0)["start"] = json!(40);
    b["tracks"].as_array_mut().unwrap().reverse();
    let msg = ClientMsg::Op { id: 7, patch: diff(&doc(), &b, &[]) };
    let line = serde_json::to_string(&msg).unwrap();
    assert!(!line.contains('\n'));
    assert_eq!(serde_json::from_str::<ClientMsg>(&line).unwrap(), msg);
}

#[test]
fn a_media_key_cannot_name_a_file_outside_the_store() {
    use filmcraft_collab::room::media_key_ok;
    assert!(media_key_ok("1772c-e0aa547f6e33283f"));
    for bad in ["", "..", "../1772c", "a/b", "a\\b", "1772c.part", "1772c e0", &"a".repeat(65)] {
        assert!(!media_key_ok(bad), "{bad:?} would be accepted");
    }
}

#[test]
fn a_relay_other_machines_can_reach_is_told_apart_from_a_local_one() {
    use filmcraft_collab::room::open_to_others;
    for local in ["127.0.0.1", "127.0.0.2", "::1", "[::1]", "localhost"] {
        assert!(!open_to_others(local), "{local}");
    }
    for open in ["0.0.0.0", "::", "192.168.1.20", "10.0.0.4", "relay.example.org", ""] {
        assert!(open_to_others(open), "{open:?}");
    }
}

#[test]
fn an_order_that_names_an_id_twice_places_it_where_it_is_first_named() {
    let mut d = doc();
    apply(&mut d, &[Op::Order { path: vec![filmcraft_collab::Seg::Key("tracks".into())], ids: vec![2, 1, 2] }]);
    let ids: Vec<u64> = d["tracks"].as_array().unwrap().iter().map(|t| t["id"].as_u64().unwrap()).collect();
    assert_eq!(ids, [2, 1]);
}

#[test]
fn an_invitation_comes_back_as_it_was_sent() {
    use filmcraft_collab::Invite;
    for (relay, key) in [("192.168.1.20:9900", Some("a1b2c3")), ("example.org:4000", Some("a key / with #signs & é")), ("[::1]:9900", None)] {
        let invite = Invite::new(relay, key).unwrap();
        let link = invite.link();
        assert!(link.starts_with("filmcraft://") && !link.contains(' '), "{link}");
        assert_eq!(Invite::parse(&format!("  {link}\n")).unwrap(), invite, "{link}");
    }
    // typed by hand: no scheme, no port
    let typed = Invite::parse("example.org#k").unwrap();
    assert_eq!((typed.relay.as_str(), typed.key.as_deref()), ("example.org:9900", Some("k")));
}

#[test]
fn what_is_not_an_invitation_is_refused_with_a_reason() {
    use filmcraft_collab::Invite;
    for bad in
        ["", "https://example.org/x", "filmcraft://", "filmcraft://host:port#k", "filmcraft://host:0", "filmcraft://a b:9900", "filmcraft://host:9900#%zz"]
    {
        let refused = Invite::parse(bad);
        assert!(refused.as_ref().is_err_and(|why| !why.is_empty()), "{bad:?} gave {refused:?}");
    }
}
