//! The call window (#871): a small borderless window that stays on top of other apps,
//! at the top right of the screen RustTalk is on, so a call or a voice channel invite
//! is seen while RustTalk is minimized or behind a game. It shows what rings, a DM call
//! this device places and, while RustTalk is in the background, the call it is in.
//! Phones keep their system call screens; where a second window isn't possible, the
//! pop-up inside the main window (`voice_requests::popup`) shows it all instead.

use std::time::Duration;

use eframe::egui::{
    Align, Color32, Context, CursorIcon, FontId, Frame, Id as UiId, Label, Layout, Margin, Pos2,
    Rect, Response, RichText, Sense, Stroke, Ui, Vec2, ViewportBuilder, ViewportCommand,
    ViewportId,
};
use rusttalk_core::messages::VoiceAnswer;

use super::{Home, user_bar, voice_requests::ARM};
use crate::{
    audio::Corner,
    call, notify,
    server::{CallState, Id},
    ui::{self, Look},
    voice_requests::{Incoming, State},
};

/// The window's width, in points.
const WIDTH: f32 = 300.0;
const AVATAR: f32 = 40.0;
const PADDING: f32 = ui::SPACE_M;
/// Before the first frame measured the content.
const START_HEIGHT: f32 = 180.0;

/// What shows: an invite or a call that rings, a call this device places, or the call
/// it is in. One at a time, what rings first.
#[derive(Clone)]
enum Card {
    Ringing {
        request: Incoming,
        armed: bool,
        hushed: bool,
    },
    Invite {
        request: Incoming,
        server: String,
        armed: bool,
    },
    Calling {
        index: Option<usize>,
        person: Id,
        name: String,
    },
    Call {
        index: usize,
        channel: Id,
        /// The other person in a DM call.
        person: Option<Id>,
        title: String,
    },
}

/// Which thing a card is about, to time it and to keep it hidden.
#[derive(Clone, PartialEq)]
enum Key {
    /// An incoming request's or an outgoing call's message ID.
    Message(Id),
    Call(url::Url, Id),
}

#[derive(Clone, Default)]
struct Memory {
    /// What shows and since when, in the window's clock.
    shown: Option<(Key, f64)>,
    /// The call this device is in and since when it is connected.
    call: Option<(Key, f64)>,
    /// What the person closed the window on.
    hidden: Option<Key>,
    /// The screen the main window was last seen on, in points.
    monitor: Option<Rect>,
    /// The main screen's free area, in points, from `set_screen`.
    screen: Option<Rect>,
    /// Where the window is put, and whether the person dragged it from there.
    place: Option<Pos2>,
    moved: bool,
    /// The call bar's × was clicked: it asks whether to hide it once or for good.
    closing: bool,
    /// The content's height in the last frame, which the window takes.
    height: f32,
}

enum Action {
    Answer(VoiceAnswer),
    MutePerson,
    Hush,
    HangUp,
    Open,
    /// The person dragged the window: it stays where they leave it.
    Moved,
    /// The call bar's ×: ask whether to hide it for this call or for good.
    AskHide,
    KeepShowing,
    Hide,
    /// Hide the call bar in every call, until turned on again in Settings.
    HideForever,
}

impl Card {
    fn text(&self, elapsed: f64) -> (String, String) {
        let time = clock(elapsed);
        match self {
            Self::Ringing { request, .. } => (
                t!("dm_call.calling_you", name = request.name),
                t!("call_window.ringing_for", time = time),
            ),
            Self::Invite {
                request, server, ..
            } => (
                t!("voice_request.asks_you", name = request.name),
                t!(
                    "call_window.invite_place",
                    channel = request.channel_name,
                    server = server
                ),
            ),
            Self::Calling { name, .. } => (name.clone(), t!("call_window.ringing", time = time)),
            Self::Call { title, .. } => (title.clone(), t!("call_window.connected", time = time)),
        }
    }
}

/// What the window would show now, and what about.
fn pick(home: &mut Home, time: f64) -> Option<(Key, Card)> {
    if let Some(request) = home.requests.incoming.first().cloned() {
        let key = Key::Message(request.id);
        let armed = time - home.requests.on_top_since(request.id, time) >= ARM;
        let card = if request.call {
            let hushed = home.requests.hushed == Some(request.id);
            Card::Ringing {
                request,
                armed,
                hushed,
            }
        } else {
            let server = (home.index(&request.server))
                .map(|index| home.servers[index].name().to_owned())
                .unwrap_or_default();
            Card::Invite {
                request,
                server,
                armed,
            }
        };
        return Some((key, card));
    }
    let calling = (home.requests.outgoing.iter())
        .find(|sent| sent.state == State::Waiting && sent.call.is_some());
    if let Some(sent) = calling {
        let index = (sent.call.as_ref()).and_then(|(server, _)| home.index(server));
        let card = Card::Calling {
            index,
            person: sent.person,
            name: sent.name.clone(),
        };
        return Some((Key::Message(sent.id), card));
    }
    let call = (home.voice.call.as_ref()).filter(|call| call.state == CallState::Connected)?;
    let index = home.index(&call.server)?;
    let server = &home.servers[index];
    let person = (server.dir.dms.iter())
        .find(|dm| dm.channel == call.channel)
        .map(|dm| dm.peer);
    let title = match person {
        Some(person) => server.member_name(&person),
        None => (server.channel(&call.channel))
            .map(|channel| channel.name.clone())
            .unwrap_or_default(),
    };
    let key = Key::Call(call.server.clone(), call.channel);
    let card = Card::Call {
        index,
        channel: call.channel,
        person,
        title,
    };
    Some((key, card))
}

/// Whether `key` still is something to show.
fn exists(home: &Home, key: &Key) -> bool {
    match key {
        Key::Message(id) => {
            home.requests.incoming.iter().any(|r| r.id == *id)
                || (home.requests.outgoing.iter())
                    .any(|sent| sent.id == *id && sent.state == State::Waiting)
        }
        Key::Call(server, channel) => (home.voice.call.as_ref())
            .is_some_and(|call| call.server == *server && call.channel == *channel),
    }
}

/// Show the window while something calls for it, each frame from the main window.
/// Returns the request or outgoing call it shows, which the pop-up then leaves out.
pub(super) fn show(ctx: &Context, home: &mut Home) -> Option<Id> {
    if ctx.embed_viewports() {
        return None;
    }
    let mut memory = memory(ctx);
    let shown = frame(ctx, home, &mut memory);
    ctx.data_mut(|data| data.insert_temp(memory_id(), memory));
    shown
}

fn memory_id() -> UiId {
    UiId::unique("call window")
}

/// Keep the main screen's free area, in points, which only `App::logic` can ask the
/// system for: the window opens in its corner.
pub(super) fn set_screen(ctx: &Context, screen: Option<Rect>) {
    let mut memory = memory(ctx);
    memory.screen = screen;
    ctx.data_mut(|data| data.insert_temp(memory_id(), memory));
}

fn memory(ctx: &Context) -> Memory {
    ctx.data(|data| data.get_temp(memory_id()))
        .unwrap_or_default()
}

/// Whether the window should open but isn't open yet. A minimized main window gets no
/// `ui` pass, which `show` needs, so it asks for one when this is true.
pub(super) fn waiting(ctx: &Context, home: &Home) -> bool {
    let memory = memory(ctx);
    if ctx.embed_viewports() || memory.shown.is_some() {
        return false;
    }
    let calling = (home.requests.outgoing.iter())
        .any(|sent| sent.state == State::Waiting && sent.call.is_some());
    let connected = home.voice.audio.settings().call_bar
        && (home.voice.call.as_ref())
            .filter(|call| call.state == CallState::Connected)
            .is_some_and(|call| {
                memory.hidden != Some(Key::Call(call.server.clone(), call.channel))
            });
    !home.requests.incoming.is_empty() || calling || connected
}

fn frame(ctx: &Context, home: &mut Home, memory: &mut Memory) -> Option<Id> {
    let time = ctx.input(|input| input.time);
    let main = ctx.input(|input| input.viewport().clone());
    let minimized = main.minimized == Some(true);
    let focused = main.focused.unwrap_or(true) && !minimized;
    if !minimized && let (Some(outer), Some(size)) = (main.outer_rect, main.monitor_size) {
        memory.monitor = Some(monitor(outer, size));
    }
    // The call's clock runs while a ring covers it.
    let connected = (home.voice.call.as_ref())
        .filter(|call| call.state == CallState::Connected)
        .map(|call| Key::Call(call.server.clone(), call.channel));
    if connected.as_ref() != memory.call.as_ref().map(|(key, _)| key) {
        memory.call = connected.map(|key| (key, time));
    }
    if memory.hidden.as_ref().is_some_and(|key| !exists(home, key)) {
        memory.hidden = None;
    }

    let settings = home.voice.audio.settings();
    let picked = pick(home, time);
    let open = (picked.as_ref()).is_some_and(|(key, card)| {
        opens(
            key,
            card,
            memory.hidden.as_ref(),
            focused,
            settings.call_bar,
        )
    });
    let Some((key, card)) = picked.filter(|_| open) else {
        (memory.shown, memory.place, memory.moved) = (None, None, false);
        memory.closing = false;
        return None;
    };
    if memory.shown.as_ref().map(|(shown, _)| shown) != Some(&key) {
        memory.shown = Some((key.clone(), time));
        memory.closing = false;
    }
    let since = match (&key, &memory.call) {
        (Key::Call(..), Some((_, since))) => *since,
        _ => memory.shown.as_ref().map_or(time, |(_, since)| *since),
    };
    let height = if memory.height > 0.0 {
        memory.height
    } else {
        START_HEIGHT
    };
    // Where the person last dragged it; else in the chosen corner of the main screen,
    // growing from it as the content changes.
    if !memory.moved {
        let size = Vec2::new(WIDTH, height);
        memory.place = match settings.call_window_place {
            Some([x, y]) => Some(Pos2::new(x, y)),
            None => (memory.screen.or(memory.monitor))
                .map(|screen| place(screen, settings.call_window_corner, size)),
        };
    }
    let mut builder = ViewportBuilder::default()
        .with_title(t!("call_window.header"))
        .with_inner_size([WIDTH, height])
        .with_decorations(false)
        .with_resizable(false)
        .with_always_on_top()
        .with_taskbar(false)
        // A game in front keeps the keyboard.
        .with_active(false);
    if let Some(place) = memory.place {
        builder = builder.with_position(place);
    }
    // The clock on the card.
    ctx.request_repaint_after(Duration::from_secs(1));
    let elapsed = time - since;
    let id = ViewportId::from_hash_of("rusttalk call window");
    let closing = memory.closing;
    let (action, measured, outer, held) = ctx.show_viewport_immediate(id, builder, |ui, _class| {
        // The window has no title bar: it moves from anywhere but its buttons, which
        // are added later and so take the pointer first. Its text isn't selectable,
        // or a drag on a name would select it instead.
        ui.style_mut().interaction.selectable_labels = false;
        let grab = ui
            .interact(
                ui.max_rect(),
                UiId::unique("call window grab"),
                Sense::drag(),
            )
            .on_hover_cursor(CursorIcon::Grab);
        let shown = Frame::new()
            .fill(ui::colors(ui).main)
            .stroke(Stroke::new(1.0, ui::colors(ui).border))
            .inner_margin(Margin::same(PADDING as i8))
            .show(ui, |ui| {
                ui.set_width(WIDTH - 2.0 * PADDING);
                body(ui, home, &card, elapsed, closing)
            });
        let dragged = grab.drag_started() && ui.ctx().viewport_id() != ViewportId::ROOT;
        if dragged {
            ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
        }
        let closed = ui.input(|input| input.viewport().close_requested());
        let action = (shown.inner)
            .or(dragged.then_some(Action::Moved))
            .or(closed.then_some(Action::Hide));
        let (outer, held) =
            ui.input(|input| (input.viewport().outer_rect, input.pointer.any_down()));
        (action, shown.response.rect.height(), outer, held)
    });
    memory.height = measured;
    // Once a drag ends, the window stays there, also in later calls.
    if memory.moved
        && !held
        && let Some(outer) = outer
        && memory.place != Some(outer.min)
    {
        memory.place = Some(outer.min);
        let mut settings = home.voice.audio.settings();
        settings.call_window_place = Some([outer.min.x, outer.min.y]);
        home.voice.audio.set_settings(settings);
    }
    let shown = match &key {
        Key::Message(id) => Some(*id),
        Key::Call(..) => None,
    };
    if let Some(action) = action {
        apply(ctx, home, memory, key, &card, action, time);
    }
    shown
}

/// Whether the window opens for `card`: not when the person closed it, and the bar of
/// the call this device is in only over other apps, and only while `bar` is on.
fn opens(key: &Key, card: &Card, hidden: Option<&Key>, focused: bool, bar: bool) -> bool {
    hidden != Some(key) && !(matches!(card, Card::Call { .. }) && (focused || !bar))
}

fn apply(
    ctx: &Context,
    home: &mut Home,
    memory: &mut Memory,
    key: Key,
    card: &Card,
    action: Action,
    time: f64,
) {
    let request = match card {
        Card::Ringing { request, .. } | Card::Invite { request, .. } => Some(request),
        _ => None,
    };
    match action {
        Action::Answer(answer) => {
            if let Some(request) = request {
                home.answer(request, answer, time);
            }
        }
        Action::MutePerson => {
            if let Some(request) = request {
                home.requests.mute(request.person, notify::unix_now());
            }
        }
        Action::Hush => home.requests.hushed = request.map(|request| request.id),
        // An outgoing call hangs up like the pop-up's button; a call like the call bar's.
        Action::HangUp if matches!(card, Card::Calling { .. }) => call::leave(home),
        Action::HangUp => {
            if call::phone::leave_or_ask(home, call::phone::Leave::Leave) {
                // The question waits in the main window.
                open_main(ctx);
            } else {
                call::leave(home);
            }
        }
        Action::Open => open_main(ctx),
        Action::AskHide => memory.closing = true,
        Action::KeepShowing => memory.closing = false,
        Action::Hide => (memory.hidden, memory.closing) = (Some(key), false),
        Action::HideForever => {
            (memory.hidden, memory.closing) = (Some(key), false);
            let mut settings = home.voice.audio.settings();
            settings.call_bar = false;
            home.voice.audio.set_settings(settings);
        }
        Action::Moved => memory.moved = true,
    }
}

fn open_main(ctx: &Context) {
    ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Focus);
}

/// The screen a window at `outer` is on, given that screen's size. Screens of one size
/// side by side, the most common setup, come out exact; egui gives no screen's origin.
fn monitor(outer: Rect, size: Vec2) -> Rect {
    let center = outer.center();
    let min = Pos2::new(
        (center.x / size.x).floor() * size.x,
        (center.y / size.y).floor() * size.y,
    );
    Rect::from_min_size(min, size)
}

/// The window's top left corner in `corner` of `screen`, a margin in from its edges.
fn place(screen: Rect, corner: Corner, size: Vec2) -> Pos2 {
    let margin = ui::SPACE_L;
    let left = matches!(corner, Corner::TopLeft | Corner::BottomLeft);
    let top = matches!(corner, Corner::TopLeft | Corner::TopRight);
    Pos2::new(
        if left {
            screen.left() + margin
        } else {
            screen.right() - size.x - margin
        },
        if top {
            screen.top() + margin
        } else {
            screen.bottom() - size.y - margin
        },
    )
}

/// 0:07, 3:41 or 1:02:09.
fn clock(seconds: f64) -> String {
    let seconds = seconds.max(0.0) as u64;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// The window's content: a header, who and what, and the buttons.
fn body(ui: &mut Ui, home: &Home, card: &Card, elapsed: f64, closing: bool) -> Option<Action> {
    let mut action = None;
    let muted = ui::colors(ui).muted;
    let bar = matches!(card, Card::Call { .. });
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if bar && !closing && ui::small_close(ui, t!("call_window.hide")).clicked() {
                action = Some(Action::AskHide);
            }
            let pin = RichText::new("📌").size(ui::TEXT_CAPTION).color(muted);
            ui.add(Label::new(pin).selectable(false))
                .on_hover_text(t!("call_window.on_top"));
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                // Not selectable, so a drag on it moves the window.
                let header = Label::new(ui::caption(t!("call_window.header")))
                    .selectable(false)
                    .truncate();
                ui.add(header);
            });
        });
    });
    if bar && closing {
        ui.add_space(ui::SPACE_S);
        ui.add(Label::new(ui::bold(t!("call_window.hide_ask"))).wrap());
        let hint = RichText::new(t!("call_window.hide_where"))
            .size(ui::TEXT_SMALL)
            .color(muted);
        ui.add(Label::new(hint).wrap());
        ui.add_space(ui::SPACE_M);
        let full = ui.available_width();
        if ui::wide_button(ui, t!("call_window.hide_once"), true, full).clicked() {
            action = Some(Action::Hide);
        }
        let labels = [t!("call_window.hide_forever"), t!("common.cancel")];
        let [forever, cancel] = pair(ui, labels, |ui, _, label, width| {
            ui::wide_button(ui, label, false, width)
        });
        if forever {
            action = Some(Action::HideForever);
        } else if cancel {
            action = Some(Action::KeepShowing);
        }
        return action;
    }
    ui.add_space(ui::SPACE_S);
    let (title, subtitle) = card.text(elapsed);
    ui.horizontal(|ui| {
        picture(ui, home, card);
        ui.vertical(|ui| {
            ui.add(Label::new(ui::bold(title)).wrap());
            let subtitle = RichText::new(subtitle).size(ui::TEXT_SMALL).color(muted);
            ui.add(Label::new(subtitle).wrap());
        });
    });
    ui.add_space(ui::SPACE_M);
    let full = ui.available_width();
    match card {
        Card::Ringing {
            request,
            armed,
            hushed,
        } => {
            ui.add_enabled_ui(*armed, |ui| {
                let labels = [t!("voice_request.decline"), t!("dm_call.accept")];
                let [decline, accept] = pair(ui, labels, |ui, at, label, width| {
                    if at == 0 {
                        ui::danger_wide(ui, label, width)
                    } else {
                        ui::success_wide(ui, label, width)
                    }
                });
                let mute = fitting(ui, full, &request.name, |name| {
                    t!("call_window.mute_person", name = name)
                });
                let labels = [t!("call_window.mute_ringing"), mute.as_str()];
                let [hush, mute] = pair(ui, labels, |ui, at, label, width| {
                    if at == 0 {
                        (ui.add_enabled_ui(!hushed, |ui| ui::wide_button(ui, label, false, width)))
                            .inner
                    } else {
                        ui::wide_button(ui, label, false, width)
                            .on_hover_text(t!("voice_request.mute"))
                    }
                });
                for (clicked, picked) in [
                    (accept, Action::Answer(VoiceAnswer::Joining)),
                    (decline, Action::Answer(VoiceAnswer::Declined)),
                    (hush, Action::Hush),
                    (mute, Action::MutePerson),
                ] {
                    if clicked {
                        action = Some(picked);
                    }
                }
            });
        }
        Card::Invite { armed, .. } => {
            ui.add_enabled_ui(*armed, |ui| {
                // Join gets its own row, so the three fit in every language.
                if ui::wide_button(ui, t!("voice_request.join"), true, full).clicked() {
                    action = Some(Action::Answer(VoiceAnswer::Joining));
                }
                let labels = [t!("voice_request.decline"), t!("voice_request.later")];
                let [decline, later] = pair(ui, labels, |ui, _, label, width| {
                    ui::wide_button(ui, label, false, width)
                });
                if decline {
                    action = Some(Action::Answer(VoiceAnswer::Declined));
                } else if later {
                    action = Some(Action::Answer(VoiceAnswer::Later));
                }
                ui.separator();
                if ui::secondary(ui, t!("voice_request.mute")).clicked() {
                    action = Some(Action::MutePerson);
                }
            });
        }
        Card::Calling { .. } => {
            if ui::danger_wide(ui, t!("dm_call.cancel"), full).clicked() {
                action = Some(Action::HangUp);
            }
        }
        Card::Call { .. } => {
            let size = Vec2::new(44.0, ui::ICON_BUTTON);
            ui.horizontal(|ui| {
                user_bar::mic_button(ui, home, size);
                user_bar::deafen_button(ui, home, size);
                if ui::icon_button(ui, "↗", t!("call_window.open"), Look::Plain, size).clicked() {
                    action = Some(Action::Open);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui::icon_button(ui, "📞", t!("call.leave"), Look::Danger, size).clicked() {
                        action = Some(Action::HangUp);
                    }
                });
            });
        }
    }
    action
}

/// The person's picture or initials; a channel's initials.
fn picture(ui: &mut Ui, home: &Home, card: &Card) {
    let face = |ui: &mut Ui, index: Option<usize>, person: &Id, name: &str| match index {
        Some(index) => super::face(ui, &home.servers[index].dir, person, name, AVATAR, false),
        None => super::avatar(ui, person, name, AVATAR),
    };
    match card {
        Card::Ringing { request, .. } | Card::Invite { request, .. } => face(
            ui,
            home.index(&request.server),
            &request.person,
            &request.name,
        ),
        Card::Calling {
            index,
            person,
            name,
        } => face(ui, *index, person, name),
        Card::Call {
            index,
            person: Some(person),
            title,
            ..
        } => face(ui, Some(*index), person, title),
        Card::Call { channel, title, .. } => super::avatar(ui, channel, title, AVATAR),
    };
}

/// Two buttons side by side when both labels fit half the row, else one above the
/// other, so no language pushes one past the window's edge.
fn pair(
    ui: &mut Ui,
    labels: [&str; 2],
    add: impl Fn(&mut Ui, usize, &str, f32) -> Response,
) -> [bool; 2] {
    let full = ui.available_width();
    let half = (full - ui.spacing().item_spacing.x) / 2.0;
    let fits = labels.iter().all(|label| button_width(ui, label) <= half);
    let mut clicked = [false; 2];
    if fits {
        ui.horizontal(|ui| {
            for (at, label) in labels.iter().enumerate() {
                clicked[at] = add(ui, at, label, half).clicked();
            }
        });
    } else {
        for (at, label) in labels.iter().enumerate() {
            clicked[at] = add(ui, at, label, full).clicked();
        }
    }
    clicked
}

/// `label` with `name`, the name shortened until its button fits `width`.
fn fitting(ui: &Ui, width: f32, name: &str, label: impl Fn(&str) -> String) -> String {
    let mut chars: Vec<char> = name.chars().collect();
    let mut text = label(name);
    while button_width(ui, &text) > width && chars.pop().is_some() {
        text = label(&format!("{}…", chars.iter().collect::<String>()));
    }
    text
}

/// How wide a kit button with `label` is at least.
fn button_width(ui: &Ui, label: &str) -> f32 {
    let font = FontId::new(ui::TEXT_BODY, ui::bold_family());
    let text = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER);
    text.size().x + 2.0 * ui.spacing().button_padding.x
}

#[cfg(test)]
mod tests {
    use egui_kittest::{Harness, kittest::Queryable};
    use rusttalk_core::messages::VoiceRequest;
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::*;
    use crate::{
        home::voice_requests::tests::{Screen, home, window},
        i18n::{LANGS, text_in},
        net::Command,
        server::{Body, Msg},
    };

    const LOUNGE: Id = [2; 32];
    const ANN: Id = [7; 32];
    const DM: Id = [9; 32];

    /// The app as `window` makes it, where a second window can open.
    fn separate(dark: bool) -> (Harness<'static, Option<Screen>>, UnboundedReceiver<Command>) {
        let (harness, sent) = window(Vec2::new(900.0, 600.0), dark);
        // Kittest has no second native window: egui draws it inside, as on a phone.
        harness.ctx.set_embed_viewports(false);
        (harness, sent)
    }

    /// Ann rings in `room`: the DM for a call, the Lounge for an invite.
    fn rings(harness: &mut Harness<'static, Option<Screen>>, id: u8, room: Id) {
        let ctx = harness.ctx.clone();
        let now = notify::unix_now();
        let msg = Msg {
            backfilled: false,
            id: [id; 32],
            person: ANN,
            at: now,
            reply_to: None,
            quoted_author: None,
            edit_of: None,
            body: Body::VoiceRequest(VoiceRequest::Ask(room, now)),
            files: Vec::new(),
            live: None,
            sticker: None,
            replicas: Vec::new(),
            copy_files: Vec::new(),
        };
        let home = home(harness);
        home.voice.call = None;
        home.arrived(&ctx, 0, DM, msg);
        harness.run_steps(2);
    }

    fn commands(sent: &mut UnboundedReceiver<Command>) -> Vec<Command> {
        std::iter::from_fn(|| sent.try_recv().ok()).collect()
    }

    #[test]
    fn a_call_rings_in_its_own_window_and_not_in_the_card() {
        let (mut harness, mut sent) = separate(true);
        rings(&mut harness, 3, DM);
        let calling = harness.query_all_by_label_contains("Ann is calling you");
        assert_eq!(calling.count(), 1);
        assert!(harness.query_by_label("Mute ringing").is_some());
        // Like the card, it ignores clicks as it appears.
        harness.get_by_label("Accept").click();
        harness.run_steps(1);
        let early = commands(&mut sent);
        assert!(
            !early
                .iter()
                .any(|c| matches!(c, Command::CheckVoiceDestination { .. }))
        );
        harness.run_steps(12);
        harness.get_by_label("Accept").click();
        harness.run_steps(2);
        assert!(
            commands(&mut sent)
                .iter()
                .any(|c| matches!(c, Command::CheckVoiceDestination { channel: DM, .. }))
        );
    }

    #[test]
    fn muting_the_ring_keeps_the_call_and_muting_ann_ends_it() {
        let (mut harness, mut sent) = separate(false);
        rings(&mut harness, 3, DM);
        harness.run_steps(12);
        harness.get_by_label("Mute ringing").click();
        harness.run_steps(2);
        let shown = home(&mut harness);
        assert_eq!(shown.requests.hushed, Some([3; 32]));
        assert_eq!(shown.requests.incoming.len(), 1);
        harness.get_by_label("Mute Ann").click();
        harness.run_steps(2);
        assert!(home(&mut harness).requests.incoming.is_empty());
        let answered = commands(&mut sent)
            .into_iter()
            .any(|c| matches!(c, Command::Send(draft) if draft.voice_request.is_some()));
        assert!(!answered);
        assert!(harness.query_by_label_contains("is calling you").is_none());
    }

    #[test]
    fn an_invite_puts_join_on_its_own_row() {
        let (mut harness, mut sent) = separate(true);
        rings(&mut harness, 3, LOUNGE);
        assert_eq!(
            (harness.query_all_by_label_contains("Ann asks you to join")).count(),
            1
        );
        let join = harness.get_by_label("Join now").rect();
        let decline = harness.get_by_label("Decline").rect();
        let later = harness.get_by_label("I'll come later").rect();
        assert!(decline.top() >= join.bottom());
        // English fits side by side, inside Join's width.
        assert_eq!(decline.top(), later.top());
        assert!(decline.left() >= join.left() - 0.5 && later.right() <= join.right() + 0.5);
        harness.run_steps(12);
        harness.get_by_label("I'll come later").click();
        harness.run_steps(2);
        assert!(commands(&mut sent).iter().any(|c| matches!(
            c,
            Command::Send(crate::net::Draft {
                voice_request: Some(VoiceRequest::Answer(_, VoiceAnswer::Later)),
                ..
            })
        )));
    }

    #[test]
    fn every_language_fits_the_window() {
        let mut harness = Harness::builder().build_ui_state(
            |ui, checked: &mut bool| {
                if *checked {
                    return;
                }
                *checked = true;
                let inner = WIDTH - 2.0 * PADDING;
                for lang in LANGS {
                    for key in [
                        "voice_request.join",
                        "voice_request.decline",
                        "voice_request.later",
                        "voice_request.mute",
                        "dm_call.accept",
                        "dm_call.cancel",
                        "call_window.mute_ringing",
                    ] {
                        let width = button_width(ui, text_in(lang, key));
                        assert!(width <= inner, "{lang:?} {key}: {width}");
                    }
                    let label = text_in(lang, "call_window.mute_person");
                    let long = "Wolfgang Amadeus Mozart der Zweite";
                    let fit = fitting(ui, inner, long, |name| label.replace("{name}", name));
                    assert!(button_width(ui, &fit) <= inner, "{lang:?}: {fit}");
                    assert!(fit.contains('…'), "{lang:?}: {fit}");
                }
            },
            true,
        );
        ui::install(&harness.ctx);
        *harness.state_mut() = false;
        harness.run_steps(2);
        assert!(*harness.state());
    }

    #[test]
    fn the_call_bar_shows_over_other_apps_until_closed() {
        let call = Key::Call("https://friends.example.org/".parse().unwrap(), DM);
        let bar = Card::Call {
            index: 0,
            channel: DM,
            person: Some(ANN),
            title: "Ann".into(),
        };
        assert!(!opens(&call, &bar, None, true, true));
        assert!(opens(&call, &bar, None, false, true));
        assert!(!opens(&call, &bar, Some(&call), false, true));
        // Turned off for good, it never shows.
        assert!(!opens(&call, &bar, None, false, false));
        // What rings shows over RustTalk too.
        let calling = Card::Calling {
            index: Some(0),
            person: ANN,
            name: "Ann".into(),
        };
        assert!(opens(
            &Key::Message([3; 32]),
            &calling,
            Some(&call),
            true,
            false
        ));
        // Its × asks whether to hide it for this call or for good.
        let (mut app, _sent) = window(Vec2::new(900.0, 600.0), true);
        let screen = app.state_mut().take().unwrap();
        type State = (Option<Screen>, bool, Vec<&'static str>);
        let mut alone = Harness::builder()
            .with_size(Vec2::new(WIDTH, 300.0))
            .build_ui_state(
                move |ui, (screen, closing, picked): &mut State| {
                    if let Some((home, ..)) = screen {
                        match body(ui, home, &bar, 221.0, *closing) {
                            Some(Action::AskHide) => *closing = true,
                            Some(Action::KeepShowing) => *closing = false,
                            Some(Action::Hide) => picked.push("once"),
                            Some(Action::HideForever) => picked.push("forever"),
                            _ => {}
                        }
                    }
                },
                (None, false, Vec::new()),
            );
        ui::install(&alone.ctx);
        alone.state_mut().0 = Some(screen);
        alone.run_steps(2);
        assert!(alone.query_by_label_contains("Connected · 3:41").is_some());
        alone.get_by_label("Hide the call bar").click();
        alone.run_steps(2);
        assert!(alone.state().1);
        assert!(alone.query_by_label_contains("Connected · 3:41").is_none());
        alone.get_by_label("Cancel").click();
        alone.run_steps(2);
        assert!(!alone.state().1);
        alone.get_by_label("Hide the call bar").click();
        alone.run_steps(2);
        alone.get_by_label("Only for this call").click();
        alone.run_steps(2);
        alone.get_by_label("Don't show again").click();
        alone.run_steps(2);
        assert_eq!(alone.state().2, ["once", "forever"]);
    }

    #[test]
    fn hanging_up_the_outgoing_call_takes_it_back() {
        let (mut harness, mut sent) = separate(true);
        home(&mut harness).call(ANN, 0.0);
        harness.run_steps(2);
        commands(&mut sent);
        assert!(harness.query_by_label_contains("Ringing…").is_some());
        // Not twice: the card leaves out what the window shows.
        assert!(harness.query_by_label_contains("Calling Ann").is_none());
        harness.get_by_label("Hang up").click();
        harness.run_steps(2);
        assert!(
            commands(&mut sent)
                .iter()
                .any(|c| matches!(c, Command::LeaveVoice))
        );
        assert!(home(&mut harness).requests.outgoing.is_empty());
    }

    #[test]
    fn clock_counts_minutes_and_hours() {
        assert_eq!(clock(7.4), "0:07");
        assert_eq!(clock(221.0), "3:41");
        assert_eq!(clock(3729.0), "1:02:09");
    }

    #[test]
    fn the_screen_is_the_one_under_the_window() {
        let size = Vec2::new(1920.0, 1080.0);
        let main = Rect::from_min_size(Pos2::new(2100.0, 100.0), Vec2::new(1100.0, 700.0));
        assert_eq!(monitor(main, size).min, Pos2::new(1920.0, 0.0));
        let left = Rect::from_min_size(Pos2::new(-1500.0, 50.0), Vec2::new(1100.0, 700.0));
        assert_eq!(monitor(left, size).min, Pos2::new(-1920.0, 0.0));
    }

    #[test]
    fn the_window_opens_in_the_chosen_corner_of_the_free_area() {
        // A 1920 x 1080 screen with a 48 px taskbar along the bottom.
        let screen = Rect::from_min_max(Pos2::ZERO, Pos2::new(1920.0, 1032.0));
        let size = Vec2::new(WIDTH, 200.0);
        let m = ui::SPACE_L;
        let at = |corner| place(screen, corner, size);
        assert_eq!(
            at(Corner::BottomRight),
            Pos2::new(1920.0 - WIDTH - m, 1032.0 - 200.0 - m)
        );
        assert_eq!(at(Corner::BottomLeft), Pos2::new(m, 1032.0 - 200.0 - m));
        assert_eq!(at(Corner::TopRight), Pos2::new(1920.0 - WIDTH - m, m));
        assert_eq!(at(Corner::TopLeft), Pos2::new(m, m));
        assert_eq!(Corner::default(), Corner::BottomRight);
    }

    /// The four cards on their own at the window's width, for the pull request. Saved
    /// when `RUSTTALK_TEST_SCREENSHOTS` names a folder.
    #[test]
    fn call_window_screenshots() {
        for dark in [true, false] {
            let states: [(&str, f64); 4] = [
                ("ringing", 7.0),
                ("calling", 12.0),
                ("call", 221.0),
                ("invite", 4.0),
            ];
            for (state, elapsed) in states {
                let (mut app, _sent) = window(Vec2::new(900.0, 600.0), dark);
                match state {
                    "ringing" => rings(&mut app, 3, DM),
                    "invite" => rings(&mut app, 3, LOUNGE),
                    "calling" => {
                        home(&mut app).call(ANN, 0.0);
                        app.run_steps(2);
                    }
                    _ => {
                        if let Some(call) = &mut home(&mut app).voice.call {
                            call.channel = DM;
                        }
                    }
                }
                let look = ui::appearance(&app.ctx);
                let screen = app.state_mut().take().unwrap();
                let mut shot = Harness::builder()
                    .with_size(Vec2::new(WIDTH, 400.0))
                    .build_ui_state(
                        move |ui, screen: &mut Option<Screen>| {
                            let Some((home, ..)) = screen else {
                                return;
                            };
                            let (_, card) = pick(home, 1e9).unwrap();
                            Frame::new()
                                .fill(ui::colors(ui).main)
                                .stroke(Stroke::new(1.0, ui::colors(ui).border))
                                .inner_margin(Margin::same(PADDING as i8))
                                .show(ui, |ui| {
                                    ui.set_width(WIDTH - 2.0 * PADDING);
                                    body(ui, home, &card, elapsed, false);
                                });
                        },
                        None,
                    );
                ui::install(&shot.ctx);
                ui::apply(&shot.ctx, look);
                *shot.state_mut() = Some(screen);
                shot.run_steps(2);
                shot.fit_contents();
                if let Ok(dir) = std::env::var("RUSTTALK_TEST_SCREENSHOTS") {
                    let theme = if dark { "dark" } else { "light" };
                    let image = shot.render().unwrap();
                    image
                        .save(format!("{dir}/call-window-{state}-{theme}.png"))
                        .unwrap();
                }
            }
        }
    }
}
