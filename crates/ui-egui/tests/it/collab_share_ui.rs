//! File ▸ Share Project… and File ▸ Join a Project…, with a host program that records what it is
//! asked and goes into a room nobody answers from.

use crate::support::{Drive, Launch, builder, demo_session, driver};
use filmcraft_engine::collab::Link;
use filmcraft_ui_egui::{CollabHost, CollabRequest};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

driver!(Driver);

type Asked = Arc<Mutex<Vec<CollabRequest>>>;

/// A window on the demo project whose host program accepts every room but `refused.example`.
fn window() -> (Driver, Asked) {
    let mut d = Driver::open(demo_session(), builder());
    let asked: Asked = Arc::default();
    let seen = asked.clone();
    // the rooms' ends of the connections: kept, so the sessions stay in their rooms
    let mut rooms = Vec::new();
    d.app().hooks.collab = Some(CollabHost {
        local_room: Box::new(|| "192.0.2.7:9900".into()),
        new_key: Box::new(|| "k3y".into()),
        connect: Box::new(move |session, _, request| {
            if request.relay.starts_with("refused.example") {
                return Err("No room answers at refused.example".into());
            }
            let (to_session, recv) = std::sync::mpsc::channel::<filmcraft_engine::collab::LinkEvent>();
            rooms.push(to_session);
            session.collab_start(Link { send: Box::new(|_| true), recv, media: None }, &request.name, request.key.clone(), request.host)?;
            seen.lock().unwrap().push(request.clone());
            Ok(())
        }),
    });
    (d, asked)
}

fn dialogs(d: &mut Driver) -> Vec<Value> {
    d.ok("ui.inspect", json!({}))["dialogs"].as_array().cloned().unwrap_or_default()
}

fn dialog_keyed(d: &mut Driver, key: &str) -> Option<String> {
    dialogs(d).iter().find(|dialog| dialog["key"] == key).and_then(|dialog| dialog["id"].as_str().map(str::to_owned))
}

fn invoke(d: &mut Driver, command: &str, params: Value) -> Value {
    d.call("engine.execute", json!({"command": command, "params": params}))
}

#[test]
fn sharing_from_the_menu_goes_into_the_room_and_gives_the_invitation() {
    let (mut d, asked) = window();
    let menu = d.ok("ui.menu.list", json!({}));
    for id in ["file.shareProject", "file.joinProject"] {
        assert!(menu.as_array().is_some_and(|rows| rows.iter().any(|row| row["id"] == id)), "the File menu lists {id}");
    }
    d.ok("engine.execute", json!({"command": "file.shareProject", "params": {}}));
    d.frames(2);
    let form = dialog_keyed(&mut d, "collabDialog").expect("the Share Project form");
    // a room that does not answer keeps the form, with what was typed
    d.ok("ui.dialog.set", json!({"dialog": form, "field": "room", "value": "refused.example:9900"}));
    d.frames(2);
    d.ok("ui.dialog.confirm", json!({"dialog": form}));
    d.frames(3);
    assert!(dialog_keyed(&mut d, "collabDialog").is_some() && asked.lock().unwrap().is_empty(), "nothing is shared and the form stays");
    assert!(!d.app().session.collab_on());

    // the room the form proposed: this computer's, with a new key
    let form = dialog_keyed(&mut d, "collabDialog").expect("the Share Project form");
    d.ok("ui.dialog.set", json!({"dialog": form, "field": "room", "value": "192.0.2.7:9900"}));
    d.ok("ui.dialog.set", json!({"dialog": form, "field": "name", "value": "Ada"}));
    d.frames(2);
    d.ok("ui.dialog.confirm", json!({"dialog": form}));
    d.frames(4);
    assert_eq!(*asked.lock().unwrap(), [CollabRequest { relay: "192.0.2.7:9900".into(), key: Some("k3y".into()), name: "Ada".into(), host: true }]);
    assert!(d.app().session.collab_on());
    // the invitation is on screen, and asking to share again shows it instead of sharing twice
    assert!(dialog_keyed(&mut d, "collabDialog").is_some(), "the invitation is shown");
    d.ok("ui.key", json!({"key": "Escape"}));
    d.frames(3);
    let again = invoke(&mut d, "file.shareProject", json!({"room": "192.0.2.9:9900"}));
    d.frames(3);
    assert_eq!(asked.lock().unwrap().len(), 1, "{again}");
    assert!(dialog_keyed(&mut d, "collabDialog").is_some(), "the invitation again");
}

#[test]
fn sharing_by_command_answers_the_invitation_to_send() {
    let (mut d, asked) = window();
    let shared = d.ok("engine.execute", json!({"command": "file.shareProject", "params": {"room": "example.org", "key": "a b", "name": "Ada"}}));
    assert_eq!(shared["invitation"], "filmcraft://example.org:9900#a%20b");
    assert_eq!(asked.lock().unwrap()[0].relay, "example.org:9900");
    // whoever is in a room does not join another over it
    let joined = invoke(&mut d, "file.joinProject", json!({"invitation": "filmcraft://example.org:9900#a%20b", "force": true}));
    assert_eq!(joined["ok"], json!(false), "{joined}");
    assert_eq!(asked.lock().unwrap().len(), 1);
}

#[test]
fn joining_reads_the_invitation_and_asks_before_replacing_unsaved_work() {
    let (mut d, asked) = window();
    let refused = invoke(&mut d, "file.joinProject", json!({"invitation": "https://example.org/not-one"}));
    assert_eq!(refused["ok"], json!(false), "{refused}");
    assert!(asked.lock().unwrap().is_empty());

    // the open project has a change nobody saved: joining asks what becomes of it, and goes on after the answer
    d.ok("engine.execute", json!({"command": "file.newBin", "params": {"name": "Kept"}}));
    assert!(d.app().session.is_dirty());
    d.ok("engine.execute", json!({"command": "file.joinProject", "params": {"invitation": " filmcraft://example.org:4000#s3cret ", "name": "Lin"}}));
    d.frames(3);
    assert!(dialog_keyed(&mut d, "joinProject").is_some(), "the save question");
    assert!(asked.lock().unwrap().is_empty(), "nothing is joined before the answer");
    d.ok("ui.dialog.confirm", json!({"dialog": "top", "choice": "dontSave"}));
    d.frames(4);
    assert_eq!(*asked.lock().unwrap(), [CollabRequest { relay: "example.org:4000".into(), key: Some("s3cret".into()), name: "Lin".into(), host: false }]);
    assert!(d.app().session.collab_on());
}
