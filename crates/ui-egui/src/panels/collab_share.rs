//! File ▸ Share Project… and File ▸ Join a Project…: live collaboration from the menus.
//!
//! Sharing offers the open project to a room and gives an invitation, one line to send to the
//! others; joining takes the project of the room an invitation names. The connection is the host
//! program's ([`crate::CollabHost`]); the room is `filmcraft-relay`, which sharing starts on this
//! computer when no room answers at the address given.

use craft::ui::contract::{Bind, LeastWidth};
use craft::ui::patterns::form_dialogs::{DialogFields, HostedParamDialog, Param, ParamDialog, ParamKind, ParamResult};
use filmcraft_engine::collab::Invite;
use serde_json::{Value, json};

use crate::panels::command_forms::{self, Accepted, FormOwner};
use crate::{CollabRequest, FilmcraftApp, state::Mode};

pub(crate) const SHARE: &str = "file.shareProject";
pub(crate) const JOIN: &str = "file.joinProject";
/// The forms' dialog key.
const DIALOG: &str = "collabDialog";

/// The name this person is shown by unless they type another.
fn own_name() -> String {
    std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_default()
}

fn text(params: &Value, key: &str) -> Option<String> {
    params.get(key).and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty()).map(str::to_string)
}

/// `file.shareProject`. With a `room` (and `key`, `name`): share there at once and answer the
/// invitation. Without: the form, or the invitation again while the project is shared.
pub(crate) fn share(app: &mut FilmcraftApp, ctx: &egui::Context, params: &Value) -> Result<Value, String> {
    if app.hooks.collab.is_none() {
        return Err(tl!("This build cannot share a project.").to_string());
    }
    if app.session.collab_on() {
        return match app.collab_invite.clone() {
            Some(link) => open_invitation(app, ctx, link),
            None => Err(tl!("This project is already shared.").to_string()),
        };
    }
    if let Some(room) = text(params, "room") {
        let name = text(params, "name").unwrap_or_else(own_name);
        return start_sharing(app, ctx, &room, text(params, "key").as_deref(), &name).map(|link| json!({"invitation": link}));
    }
    let Some(host) = &app.hooks.collab else { return Err(tl!("This build cannot share a project.").to_string()) };
    let mut fields = DialogFields::new();
    fields.set("name", own_name());
    fields.set("room", (host.local_room)());
    fields.set("key", (host.new_key)());
    let form = HostedParamDialog::new(ctx, DIALOG, fields, |fields| {
        let ready = ["name", "room"].iter().all(|key| fields.text(key).is_some_and(|value| !value.trim().is_empty()));
        ParamDialog::new(
            DIALOG,
            tl!("Share Project"),
            vec![
                Param::new("name", tl!("Your name"), ParamKind::text("")),
                Param::new("room", tl!("Room address"), ParamKind::text("")),
                Param::new("key", tl!("Room key"), ParamKind::text("")),
                Param::content_line(
                    "aboutRoom",
                    tl!(
                        "The room is where the project is shared. With this computer's address, the room opens here and closes when everyone has left. To use a room that is already running, on a server for example, give its address and its key."
                    ),
                ),
                Param::content_line("aboutSafety", tl!("The connection is not encrypted, and anyone who has the invitation can change the project.")),
            ],
        )
        .ok_enabled(ready)
        .values(Bind::bound(fields))
        .shaped(command_forms::width(LeastWidth::Points(420)))
    });
    command_forms::open(app, ctx, form, Box::new(ShareForm))
}

struct ShareForm;

impl FormOwner for ShareForm {
    fn accept(&mut self, app: &mut FilmcraftApp, ctx: &egui::Context, result: &ParamResult) -> Accepted {
        let fields = &result.fields;
        let (name, room, key) = (fields.text("name").unwrap_or_default(), fields.text("room").unwrap_or_default(), fields.text("key").unwrap_or_default());
        match start_sharing(app, ctx, room, Some(key.trim()).filter(|key| !key.is_empty()), name.trim()) {
            Ok(_) => Accepted::Close,
            Err(why) => Accepted::Refused(why),
        }
    }
}

/// Offer the open project to the room at `room`; the invitation, which is also copied.
fn start_sharing(app: &mut FilmcraftApp, ctx: &egui::Context, room: &str, key: Option<&str>, name: &str) -> Result<String, String> {
    if app.session.collab_on() {
        return Err(tl!("This project is already shared.").to_string());
    }
    let invite = Invite::new(room, key)?;
    let request = CollabRequest { relay: invite.relay.clone(), key: invite.key.clone(), name: name.to_string(), host: true };
    let host = app.hooks.collab.as_mut().ok_or_else(|| tl!("This build cannot share a project.").to_string())?;
    (host.connect)(&mut app.session, ctx, &request)?;
    let link = invite.link();
    ctx.copy_text(link.clone());
    app.collab_invite = Some(link.clone());
    // shown on the next pass: this one may be a form's own
    app.collab_show_invite = true;
    app.ui.status = tl!("The project is shared. The invitation is copied.").to_string();
    ctx.request_repaint();
    Ok(link)
}

/// Every frame: the invitation after a share that just started.
pub(crate) fn pump(app: &mut FilmcraftApp, ctx: &egui::Context) {
    if !std::mem::take(&mut app.collab_show_invite) {
        return;
    }
    if let Some(link) = app.collab_invite.clone()
        && let Err(why) = open_invitation(app, ctx, link)
    {
        app.ui.status = why;
    }
}

struct InvitationForm;

impl FormOwner for InvitationForm {
    fn accept(&mut self, app: &mut FilmcraftApp, ctx: &egui::Context, result: &ParamResult) -> Accepted {
        // OK copies what is shown, so a second look at the invitation is also a way to copy it again
        if let Some(link) = result.fields.text("invitation").filter(|link| !link.trim().is_empty()) {
            ctx.copy_text(link.trim().to_string());
            app.ui.status = tl!("The invitation is copied.").to_string();
        }
        Accepted::Close
    }
}

/// Show the invitation to send.
fn open_invitation(app: &mut FilmcraftApp, ctx: &egui::Context, link: String) -> Result<Value, String> {
    let mut fields = DialogFields::new();
    fields.set("invitation", link);
    let form = HostedParamDialog::new(ctx, DIALOG, fields, |fields| {
        ParamDialog::new(
            DIALOG,
            tl!("Invite People"),
            vec![
                Param::new("invitation", tl!("Invitation"), ParamKind::text("")),
                Param::content_line(
                    "aboutInvitation",
                    tl!("Send this line to the people you invite. They choose Join a Project… in the File menu and paste it. OK copies it."),
                ),
                Param::content_line("aboutSafety", tl!("Anyone who has it can change this project.")),
            ],
        )
        .values(Bind::bound(fields))
        .shaped(command_forms::width(LeastWidth::Points(520)))
    });
    command_forms::open(app, ctx, form, Box::new(InvitationForm))
}

/// `file.joinProject`. With an `invitation` (and `name`): join at once, after the save question
/// when the open project has changes (`force`: without asking). Without: the form.
pub(crate) fn join(app: &mut FilmcraftApp, ctx: &egui::Context, params: &Value) -> Result<Value, String> {
    if app.hooks.collab.is_none() {
        return Err(tl!("This build cannot join a shared project.").to_string());
    }
    if let Some(invitation) = text(params, "invitation") {
        let name = text(params, "name").unwrap_or_else(own_name);
        let force = params.get("force").and_then(Value::as_bool).unwrap_or(false);
        return ask_then_join(app, ctx, &invitation, &name, force);
    }
    let mut fields = DialogFields::new();
    fields.set("name", own_name());
    let form = HostedParamDialog::new(ctx, DIALOG, fields, |fields| {
        let ready = ["name", "invitation"].iter().all(|key| fields.text(key).is_some_and(|value| !value.trim().is_empty()));
        ParamDialog::new(
            DIALOG,
            tl!("Join a Project"),
            vec![
                Param::new("invitation", tl!("Invitation"), ParamKind::text("")),
                Param::new("name", tl!("Your name"), ParamKind::text("")),
                Param::content_line("aboutJoin", tl!("Paste the invitation you were sent. The shared project opens in place of the one open here.")),
            ],
        )
        .ok_enabled(ready)
        .values(Bind::bound(fields))
        .shaped(command_forms::width(LeastWidth::Points(520)))
    });
    command_forms::open(app, ctx, form, Box::new(JoinForm))
}

struct JoinForm;

impl FormOwner for JoinForm {
    fn accept(&mut self, app: &mut FilmcraftApp, ctx: &egui::Context, result: &ParamResult) -> Accepted {
        let (invitation, name) = (result.fields.text("invitation").unwrap_or_default(), result.fields.text("name").unwrap_or_default());
        match ask_then_join(app, ctx, invitation, name.trim(), false) {
            Ok(_) => Accepted::Close,
            Err(why) => Accepted::Refused(why),
        }
    }
}

/// Join, or ask first what becomes of the open project's unsaved changes.
fn ask_then_join(app: &mut FilmcraftApp, ctx: &egui::Context, invitation: &str, name: &str, force: bool) -> Result<Value, String> {
    // read it before asking anything: a line that is not an invitation is said at once
    Invite::parse(invitation)?;
    if app.session.collab_on() {
        return Err(tl!("A shared project is open. Close it before joining another.").to_string());
    }
    if !force && let Some(asked) = super::save_prompts::ask_before_join(app, ctx, invitation, name) {
        return asked;
    }
    join_now(app, ctx, invitation, name).map(|()| json!({"joined": true}))
}

/// Take the project of the room `invitation` names.
pub(crate) fn join_now(app: &mut FilmcraftApp, ctx: &egui::Context, invitation: &str, name: &str) -> Result<(), String> {
    let invite = Invite::parse(invitation)?;
    let request = CollabRequest { relay: invite.relay.clone(), key: invite.key.clone(), name: name.to_string(), host: false };
    let host = app.hooks.collab.as_mut().ok_or_else(|| tl!("This build cannot join a shared project.").to_string())?;
    (host.connect)(&mut app.session, ctx, &request)?;
    app.collab_invite = Some(invite.link());
    // the room's project is on its way: show where it arrives
    if app.ui.mode == Mode::Home {
        app.ui.mode = Mode::Edit;
    }
    app.ui.status = tl!("Joining the shared project…").to_string();
    ctx.request_repaint();
    Ok(())
}
