//! Live collaboration: where the other people are in the Timeline (prototype).
//!
//! Each person tells the room, a few times a second at most, which sequence they have open, where
//! their playhead (while it stands still) and pointer are, which clips they have selected and
//! where a drag that runs would put its clips. None of it is part of the project or of undo. The others' is drawn over
//! the lanes in a colour per person, and a clip somebody else holds (has selected) is dimmed:
//! it cannot be selected or changed from here until they let go.

use egui::{Align2, Color32, FontId, Pos2, Rect, Stroke, StrokeKind};
use filmcraft_project::{ClipId, ItemId, Label, Sequence};
use filmcraft_time::Tick;
use serde_json::{Value, json};

use crate::FilmcraftApp;
use crate::panels::labels;

/// The shortest time between two presence messages, in seconds.
const EVERY: f64 = 0.04;

/// How long a change that was not applied stays written over the lanes, in seconds.
const REFUSAL_SHOWN: f64 = 5.0;

/// How long after their last click, key or change of selection a person still holds what they have selected, in
/// seconds. Long enough to select a clip and then act on it; short enough that a clip left selected is not in the
/// others' way.
const HOLDS_FOR: f64 = 3.0;

/// What was last told to the room, and when; the last refusal written over the lanes, and since when; and what
/// this person had selected when they last did something, and when that was.
#[derive(Default)]
pub struct Sent {
    value: Option<Value>,
    at: f64,
    refusal: (u64, f64),
    acted: (Vec<u64>, f64),
}

/// Tell the room where this person is, when it changed; draw where the others are.
pub(super) fn show(app: &mut FilmcraftApp, ui: &egui::Ui, rect: Rect, seq_id: ItemId, seq: &Sequence) {
    let peers = app.session.collab_peers();
    if !app.session.collab_live() || !app.tl.lays_out(Some(seq_id)) {
        return;
    }
    let Some(axis) = app.tl.axis else { return };

    let pointer = ui.ctx().pointer_hover_pos().filter(|p| rect.contains(*p)).and_then(|p| {
        let row = app.tl.rows.iter().find(|r| r.visible.contains(p) && p.x >= r.lane_left)?;
        Some(json!({"track": row.track.0, "time": axis.tick_at(p.x, row.lane_left).0}))
    });
    let selection: Vec<u64> = app.session.state.selection.iter().map(|c| c.0).collect();
    // Whoever stops working lets go of what they have selected: the room is told they rest.
    let now = ui.input(|i| i.time);
    let acts = app.tl.preview.is_running()
        || ui.input(|i| {
            let typed =
                |e: &egui::Event| matches!(e, egui::Event::Key { .. } | egui::Event::Text(_) | egui::Event::Paste(_) | egui::Event::Cut | egui::Event::Copy);
            i.pointer.any_down() || i.pointer.any_released() || i.events.iter().any(typed)
        });
    if acts || app.tl.presence.acted.0 != selection {
        app.tl.presence.acted = (selection.clone(), now);
    }
    let rests_in = HOLDS_FOR - (now - app.tl.presence.acted.1);
    app.session.collab_rest(rests_in <= 0.0);
    if rests_in > 0.0 {
        // nothing else draws a frame for someone who does nothing
        ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(rests_in));
    }
    let drag: Vec<Value> = if app.tl.preview.is_running() && app.tl.preview.is_of(Some(seq_id)) {
        let spans = app.tl.preview.spans().into_iter();
        spans.map(|(clip, start, duration, track)| json!({"clip": clip.0, "start": start.0, "duration": duration.0, "track": track.map(|t| t.0)})).collect()
    } else {
        Vec::new()
    };
    // While this person plays, their playhead is not sent: a line sweeping across the others'
    // timelines reads as their own playback. It is shown again where playback stops.
    let playhead = (!app.playback.playing).then(|| app.session.playhead().0);
    let mine = json!({"seq": seq_id.0, "playhead": playhead, "selection": selection, "pointer": pointer, "drag": drag});
    if app.tl.presence.value.as_ref() != Some(&mine) {
        if now - app.tl.presence.at >= EVERY {
            app.session.collab_presence(mine.clone());
            (app.tl.presence.value, app.tl.presence.at) = (Some(mine), now);
        } else {
            ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(EVERY));
        }
    }

    // A change of this person's that was just refused. The status line says it once, where few people look while
    // they drag a clip: it is written over the lanes too, for a few seconds, with the clip that was in the way.
    let refusal = app.session.collab_refusal();
    match &refusal {
        Some(r) if r.serial != app.tl.presence.refusal.0 => app.tl.presence.refusal = (r.serial, now),
        Some(_) => {}
        // a new room counts from one again
        None => app.tl.presence.refusal = (0, now),
    }
    let refusal = refusal.filter(|_| now - app.tl.presence.refusal.1 < REFUSAL_SHOWN);
    if refusal.is_some() {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
    }

    let rows = &app.tl.rows;
    let Some(lanes) = rows.iter().map(|r| Rect::from_min_max(Pos2::new(r.lane_left, r.visible.top()), r.visible.max)).reduce(|a, b| a.union(b)) else { return };
    let painter = ui.painter().with_clip_rect(lanes.intersect(rect));
    let font = FontId::proportional(11.0);
    let tag = |name: &str, color: Color32, at: Pos2| {
        let text = painter.layout_no_wrap(name.to_string(), font.clone(), Color32::BLACK);
        let back = Align2::LEFT_TOP.anchor_size(at, text.size() + egui::vec2(6.0, 2.0));
        painter.rect_filled(back, 2.0, color);
        painter.galley(back.min + egui::vec2(3.0, 1.0), text, Color32::BLACK);
    };
    // The rect of a span of a track's lane, when the track is shown.
    let span = |track: u64, start: Tick, end: Tick| {
        let row = rows.iter().find(|r| r.track.0 == track)?;
        Some(Rect::from_x_y_ranges(axis.x_of(start, row.lane_left)..=axis.x_of(end, row.lane_left), row.rect.y_range()))
    };
    // the clips somebody else holds: dimmed, framed in their colour, with their name
    for (clip, site, name) in app.session.collab_held() {
        let Some(at) = seq.find_item(clip).and_then(|(track, item)| span(track.0, item.start, item.end())) else { continue };
        painter.rect_filled(at, 2.0, Color32::from_black_alpha(120));
        painter.rect_stroke(at.shrink(1.0), 2.0, Stroke::new(2.0, color(app, site)), StrokeKind::Inside);
        tag(&name, color(app, site), at.min + egui::vec2(2.0, 2.0));
    }
    // a line of text over the lanes, on the `line`-th row from their top
    let notice = |text: String, back: Color32, line: u8| {
        let text = painter.layout_no_wrap(text, FontId::proportional(13.0), Color32::BLACK);
        let at = Pos2::new(lanes.center().x, lanes.top() + 6.0 + f32::from(line) * 30.0);
        let rect = Align2::CENTER_TOP.anchor_size(at, text.size() + egui::vec2(16.0, 8.0));
        painter.rect_filled(rect, 4.0, back);
        painter.galley(rect.min + egui::vec2(8.0, 4.0), text, Color32::BLACK);
    };
    if let Some(refusal) = &refusal {
        let (back, text) = match &refusal.by {
            Some((site, name)) => (color(app, *site), tlf!("{name} is working on a clip this would change: your change was not applied", name = name.as_str())),
            None => (ui.visuals().warn_fg_color, tl!("Someone else's change came first: yours was not applied").to_string()),
        };
        if let Some(at) = refusal.clip.and_then(|clip| seq.find_item(clip)).and_then(|(track, item)| span(track.0, item.start, item.end())) {
            painter.rect_stroke(at, 2.0, Stroke::new(4.0, back), StrokeKind::Inside);
        }
        notice(text, back, 1);
    }
    // No connection to the room for now: said for as long as it lasts, because what this person does meanwhile
    // reaches nobody yet.
    if app.session.collab_offline() {
        notice(tl!("Connection lost: reconnecting… Your changes are kept and will be sent.").to_string(), ui.visuals().warn_fg_color, 0);
    }
    for (site, name, there) in &peers {
        let Some(there) = there.as_ref().filter(|p| p["seq"].as_u64() == Some(seq_id.0)) else { continue };
        let color = color(app, *site);
        // where a drag of theirs would put its clips
        for moved in there["drag"].as_array().into_iter().flatten() {
            let (Some(clip), Some(start), Some(duration)) = (moved["clip"].as_u64(), moved["start"].as_i64(), moved["duration"].as_i64()) else { continue };
            let track = moved["track"].as_u64().or_else(|| seq.find_item(ClipId(clip)).map(|(track, _)| track.0));
            let Some(at) = track.and_then(|track| span(track, Tick(start), Tick(start.saturating_add(duration)))) else { continue };
            painter.rect_filled(at, 2.0, color.gamma_multiply(0.35));
            painter.rect_stroke(at.shrink(1.0), 2.0, Stroke::new(1.5, color), StrokeKind::Inside);
        }
        // their playhead
        if let Some(t) = there["playhead"].as_i64() {
            let x = axis.x_of(Tick(t), lanes.left());
            painter.vline(x, lanes.y_range(), Stroke::new(2.0, color));
            tag(name, color, Pos2::new(x, lanes.top()));
        }
        // their pointer
        let pointer = &there["pointer"];
        if let (Some(track), Some(t)) = (pointer["track"].as_u64(), pointer["time"].as_i64())
            && let Some(row) = rows.iter().find(|r| r.track.0 == track)
        {
            // an arrow with its tip where their pointer is
            let tip = Pos2::new(axis.x_of(Tick(t), row.lane_left), row.rect.center().y);
            let arrow = [(0.0, 0.0), (0.0, 15.0), (4.0, 11.0), (11.0, 11.0)].map(|(x, y)| tip + egui::vec2(x, y));
            painter.add(egui::Shape::convex_polygon(arrow.to_vec(), color, Stroke::new(1.0, Color32::BLACK)));
            tag(name, color, tip + egui::vec2(10.0, 14.0));
        }
    }
}

/// A person's colour: the hue of one of the project's label colours, by site, bright enough to
/// read over the lanes and under the black name.
fn color(app: &FilmcraftApp, site: u32) -> Color32 {
    let c = labels::rgba(&app.session.prefs.labels, Label::ALL[site as usize % Label::ALL.len()], None);
    let mut hsva = egui::ecolor::Hsva::from_rgb([c.r, c.g, c.b]);
    (hsva.s, hsva.v) = (hsva.s.clamp(0.45, 0.8), 1.0);
    hsva.into()
}
