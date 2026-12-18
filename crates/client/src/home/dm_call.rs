//! Calls in a DM (#829): a voice call in the DM's own room on one shared server. The
//! ring is a voice request into that room, and the call ends when the other person leaves.

use eframe::egui::{self, Rect, Sense, Ui, UiBuilder, Vec2};
use rusttalk_core::messages::{VoiceAnswer, VoiceRequest};

use super::{Home, View};
use crate::{
    call,
    friends::{AllowCalls, Relation},
    notify,
    server::{CallState, Id, Status},
    sounds::Cue,
    ui,
    voice_requests::State,
};

/// How long the other person may drop out of the room before the call ends, in seconds.
const GONE: f64 = 3.0;
/// How long a DM's room may stay empty of the other person when they were never in it.
const ALONE: f64 = 15.0;
/// What the caller hears while the other side rings, in seconds.
const RINGBACK_EVERY: f64 = 4.0;
/// The part of the DM the call takes above its chat, and its bounds.
const STAGE_SHARE: f32 = 0.45;
const STAGE_MIN: f32 = 160.0;
const STAGE_MAX: f32 = 480.0;

impl Home {
    /// Whether a call from `peer` may ring here.
    pub(super) fn calls_from(&self, peer: &Id) -> bool {
        match self.voice.audio.settings().allow_calls {
            AllowCalls::Everyone => true,
            AllowCalls::Friends => self.friends.relation(peer) == Relation::Friend,
            AllowCalls::Nobody => false,
        }
    }

    /// The DM copy to call `peer` in: the one on the server shown for the DM, else any
    /// that is online.
    fn call_room(&self, peer: &Id) -> Option<(usize, Id)> {
        let replicas = self.replicas(peer);
        let online = |(index, _): &&(usize, Id)| self.servers[*index].status == Status::Online;
        let shown = self.dm_server(peer);
        (replicas.iter().filter(online))
            .find(|(index, _)| Some(*index) == shown)
            .or_else(|| replicas.iter().find(online))
            .copied()
    }

    /// The DM call with `peer` this device is in, or the one they are in.
    pub(super) fn dm_call(&self, peer: &Id) -> Option<(usize, Id)> {
        let replicas = self.replicas(peer);
        let mine =
            |(index, channel): &&(usize, Id)| self.voice.in_call(&self.servers[*index], channel);
        let theirs = |(index, channel): &&(usize, Id)| {
            (self.servers[*index].voice.get(channel))
                .is_some_and(|peers| peers.iter().any(|p| p.person == *peer))
        };
        (replicas.iter().find(mine))
            .or_else(|| replicas.iter().find(theirs))
            .copied()
    }

    /// Call `peer` in your DM: wait in its room and ring them once in it. When they are
    /// in it already, this joins them.
    pub(super) fn call(&mut self, peer: Id, now: f64) {
        if self.friends.relation(&peer) == Relation::Blocked || self.requests.waiting(&peer) {
            return;
        }
        self.view = View::Direct(Some(peer));
        if let Some((index, channel)) = self.dm_call(&peer) {
            call::join(self, index, channel);
            return;
        }
        let (Some((index, channel)), Ok(id)) =
            (self.call_room(&peer), rusttalk_core::keys::random_key())
        else {
            self.toast = Some((t!("dm_call.unavailable").into(), now + 6.0));
            return;
        };
        call::join(self, index, channel);
        // A phone call may be asked about first, which leaves this call unstarted.
        if !call::joining(&self.voice, &self.servers, index, &channel) {
            return;
        }
        // `calls_frame` rings them once this device is connected.
        let name = self.servers[index].member_name(&peer);
        let room = (self.servers[index].address.clone(), channel);
        let sent = notify::unix_now();
        self.requests.asked(*id, peer, name, sent, Some(room));
    }

    /// Once a frame: ring, close calls their caller gave up on, and hang up a DM call
    /// that was declined, not answered, that the other person left, or that nobody else
    /// came to.
    pub(super) fn calls_frame(&mut self, time: f64) {
        let servers = &self.servers;
        let in_room = |server: &url::Url, channel: &Id, person: &Id| {
            (servers.iter().find(|s| s.address == *server))
                .and_then(|s| s.voice.get(channel))
                .is_some_and(|peers| peers.iter().any(|p| p.person == *person))
        };
        self.requests.incoming.retain_mut(|request| {
            if !request.call {
                return true;
            }
            let here = in_room(&request.server, &request.channel, &request.person);
            request.present |= here;
            here || !request.present
        });

        let current = (self.voice.call.as_ref())
            .map(|call| (call.server.clone(), call.channel))
            .filter(|(server, channel)| {
                (servers.iter().find(|s| s.address == *server))
                    .is_some_and(|s| !s.is_voice(channel) && s.is_room(channel))
            });
        let connected = current.is_some()
            && (self.voice.call.as_ref()).is_some_and(|call| call.state == CallState::Connected);
        let others = current.as_ref().is_some_and(|(server, channel)| {
            (servers.iter().find(|s| s.address == *server)).is_some_and(|s| {
                (s.voice.get(channel))
                    .is_some_and(|peers| peers.iter().any(|p| p.person != s.dir.me && !p.unknown))
            })
        });
        let voice = &self.voice;
        let joining = |(server, channel): &(url::Url, Id)| {
            (servers.iter().position(|s| s.address == *server))
                .is_some_and(|index| call::joining(voice, servers, index, channel))
        };
        // Why the call hangs up, which is what its sound says.
        let (mut hang_up, mut ringing, mut waiting) = (None, false, false);
        let (mut met, mut dial) = (Vec::new(), None);
        self.requests.outgoing.retain_mut(|sent| {
            let Some(room) = &sent.call else {
                return true;
            };
            let here = current.as_ref() == Some(room);
            match sent.state {
                // Both called at once, or they came by themselves: that answers it.
                State::Waiting if here && others => {
                    met.push((sent.person, sent.id));
                    true
                }
                State::Waiting => {
                    // Leaving the room, or a phone refused the microphone, took it back.
                    let still = joining(room);
                    if here && connected && !sent.sent {
                        dial = Some((sent.id, sent.person, room.clone()));
                    }
                    ringing |= here && sent.sent;
                    waiting |= here;
                    still
                }
                State::Answered(VoiceAnswer::Joining) => true,
                // Hangs up once: a call back in the meantime stays.
                _ => {
                    if here && !others {
                        hang_up = Some(Cue::CallDeclined);
                    }
                    sent.call = None;
                    true
                }
            }
        });
        let now = notify::unix_now();
        for (person, id) in met {
            self.requests
                .answered(&person, &id, VoiceAnswer::Joining, now);
        }
        // Ring them only once in the room, so a join that fails never rings.
        if let Some((id, peer, (server, channel))) = dial
            && let Some(index) = self.index(&server)
        {
            self.send_request(index, peer, id, VoiceRequest::Ask(channel, now));
            self.requests.dialed(&id, now);
            self.voice.audio.ringback();
            self.requests.rang = time;
        }

        // Nobody stays alone in a DM's room: once connected, the other person must
        // come, or stay, unless they are still being called.
        match current {
            None => self.requests.with = None,
            Some((server, channel)) => {
                let with = &mut self.requests.with;
                if !matches!(with, Some((s, c, ..)) if *s == server && *c == channel) {
                    *with = Some((server, channel, false, None));
                }
                if let Some((_, _, seen, alone)) = with {
                    if others {
                        (*seen, *alone) = (true, None);
                    } else if !connected || waiting {
                        *alone = None;
                    } else {
                        let since = *alone.get_or_insert(time);
                        // They hung up, or never came.
                        let (grace, why) = match *seen {
                            true => (GONE, Cue::CallEnded),
                            false => (ALONE, Cue::CallDeclined),
                        };
                        if time - since >= grace {
                            hang_up.get_or_insert(why);
                        }
                    }
                }
            }
        }
        if let Some(why) = hang_up {
            self.requests.with = None;
            // Not this person's leave: the other side ended it, or never answered.
            if self.voice.call.is_some() {
                self.voice.sounds.ending(why);
            }
            call::leave(self);
            return;
        }

        // Every call that rings, not only the request on top; one accepted waits only
        // for its check, and one a phone accepted for its microphone.
        let incoming = self.requests.call_ringing() && !self.accepted_on_phone();
        if ringing {
            if time - self.requests.rang >= RINGBACK_EVERY {
                self.requests.rang = time;
                self.voice.audio.ringback();
            }
        } else if incoming
            && !self.dnd()
            && time - self.requests.rang >= self.voice.audio.settings().call_sounds.ringtone.every()
        {
            self.requests.rang = time;
            self.voice.audio.ring();
        }
        // The ringtone is long: it stops as soon as nothing rings any more.
        let rings =
            ringing || incoming || self.requests.incoming.iter().any(|request| !request.call);
        if self.requests.ringing && !rings {
            self.voice.audio.stop_ring();
        }
        self.requests.ringing = rings;
    }

    /// A phone accepted a call and waits for its microphone: it rings no more.
    fn accepted_on_phone(&self) -> bool {
        #[cfg(any(target_os = "android", target_os = "ios"))]
        return self.voice.pending_invitation.is_some();
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        false
    }

    /// Whether `cue` from the call's roster fits a DM call: the caller hears no join
    /// sound while it still rings the other person, and their leaving is the call
    /// ending, which plays its own sound.
    pub(super) fn dm_cue(&self, cue: Cue) -> bool {
        let Some(call) = &self.voice.call else {
            return true;
        };
        let dm = (self.index(&call.server)).is_some_and(|index| {
            self.servers[index].is_room(&call.channel)
                && !self.servers[index].is_voice(&call.channel)
        });
        if !dm {
            return true;
        }
        let room = (call.server.clone(), call.channel);
        let calling = (self.requests.outgoing.iter())
            .any(|sent| sent.call.as_ref() == Some(&room) && sent.state == State::Waiting);
        match cue {
            Cue::YouJoined | Cue::ChannelChanged => !calling,
            Cue::PeerLeft => false,
            _ => true,
        }
    }
}

/// The DM header's call button: Call, or Join while the other person waits in the room.
pub(super) enum Button {
    Hidden,
    Call(bool),
    Join,
}

impl Button {
    pub(super) fn of(home: &Home, peer: &Id) -> Self {
        if home.friends.relation(peer) == Relation::Blocked {
            return Self::Hidden;
        }
        match home.dm_call(peer) {
            Some((index, channel)) if home.voice.in_call(&home.servers[index], &channel) => {
                Self::Hidden
            }
            Some(_) => Self::Join,
            None => Self::Call(home.call_room(peer).is_some() && !home.requests.waiting(peer)),
        }
    }

    /// Returns whether it was clicked.
    pub(super) fn show(&self, ui: &mut Ui, name: &str, size: Vec2) -> bool {
        match *self {
            Self::Hidden => false,
            Self::Join => ui::primary(ui, t!("dm_call.join")).clicked(),
            Self::Call(enabled) => {
                let tip = t!("dm_call.call_name", name = name);
                ui.add_enabled_ui(enabled, |ui| {
                    ui::icon_button(ui, "ðŸ“ž", &tip, ui::Look::Plain, size)
                })
                .inner
                .clicked()
            }
        }
    }
}

/// The call above the DM's chat, while this device is in it.
pub(super) fn stage(ui: &mut Ui, home: &mut Home, index: usize, channel: Id) {
    let area = ui.available_rect_before_wrap();
    let height = (area.height() * STAGE_SHARE).clamp(STAGE_MIN, STAGE_MAX);
    let mut rect = Rect::from_min_size(area.min, Vec2::new(area.width(), height));
    ui.painter()
        .rect_filled(rect, ui::RADIUS, ui::colors(ui).rail);
    let builder = UiBuilder::new().id_salt("dm call stage").max_rect(rect);
    call::stage(&mut ui.new_child(builder), home, index, channel);
    // Phones hide the sidebar and its call bar, so the call's controls come along.
    if home.layout.phone {
        let bar = Rect::from_min_size(
            egui::pos2(rect.left(), rect.bottom() + ui::SPACE_S),
            Vec2::new(rect.width(), ui::TOUCH_TARGET),
        );
        let builder = UiBuilder::new().scope_id(egui::Id::unique("dm call phone controls"));
        call::phone_controls(&mut ui.new_child(builder.max_rect(bar)), home);
        rect.max.y = bar.bottom();
    }
    ui.allocate_rect(rect, Sense::hover());
    ui.add_space(ui::SPACE_S);
}

#[cfg(test)]
mod tests {
    use eframe::egui::Vec2;
    use egui_kittest::{Harness, kittest::Queryable};
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::*;
    use crate::{
        home::voice_requests::tests::{Screen, home, window},
        net::{Command, Draft},
        server::{Body, CallState, Msg, Peer},
    };

    const ME: Id = [1; 32];
    const ANN: Id = [7; 32];
    const DM: Id = [9; 32];

    fn commands(sent: &mut UnboundedReceiver<Command>) -> Vec<Command> {
        std::iter::from_fn(|| sent.try_recv().ok()).collect()
    }

    fn peer(person: Id) -> Peer {
        Peer {
            person,
            connecting: false,
            unknown: false,
            status: Default::default(),
            apps: Vec::new(),
            screens: Vec::new(),
            camera: None,
            terminal: None,
            diagram: None,
        }
    }

    /// Who is in the DM's room, as the server reports it.
    fn room(harness: &mut Harness<'static, Option<Screen>>, people: &[Id]) {
        let rooms = &mut home(harness).servers[0].voice;
        rooms.remove(&DM);
        if !people.is_empty() {
            rooms.insert(DM, people.iter().copied().map(peer).collect());
        }
    }

    /// Ann calls from your DM's room.
    fn ann_calls(harness: &mut Harness<'static, Option<Screen>>, id: u8) {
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
            body: Body::VoiceRequest(VoiceRequest::Ask(DM, now)),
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

    fn shot(harness: &mut Harness<'static, Option<Screen>>, name: &str, size: Vec2, dark: bool) {
        if let Ok(dir) = std::env::var("RUSTTALK_TEST_SCREENSHOTS") {
            let theme = if dark { "dark" } else { "light" };
            harness
                .render()
                .unwrap()
                .save(format!("{dir}/{name}-{}x{}-{theme}.png", size.x, size.y))
                .unwrap();
        }
    }

    fn connected(harness: &mut Harness<'static, Option<Screen>>) {
        if let Some(call) = &mut home(harness).voice.call {
            call.state = CallState::Connected;
        }
    }

    fn rings_ann(commands: &[Command]) -> bool {
        commands.iter().any(|c| {
            matches!(
                c,
                Command::Send(Draft {
                    peer: Some(ANN),
                    voice_request: Some(VoiceRequest::Ask(DM, _)),
                    ..
                })
            )
        })
    }

    #[test]
    fn calling_waits_in_the_dm_room_and_rings_them() {
        let (mut harness, mut sent) = window(Vec2::new(900.0, 600.0), true);
        home(&mut harness).call(ANN, 0.0);
        harness.run_steps(2);
        let joined = commands(&mut sent);
        // The voice channel is left for the DM's room.
        assert!(joined.iter().any(|c| matches!(c, Command::LeaveVoice)));
        assert!(joined.iter().any(|c| matches!(c, Command::JoinVoice(DM))));
        // She rings only once this device is in the room.
        assert!(!rings_ann(&joined));
        let shown = home(&mut harness);
        assert!(matches!(shown.view, View::Direct(Some(ANN))));
        assert_eq!(shown.voice.call.as_ref().map(|call| call.channel), Some(DM));
        // The voice channel stays the one open on the server.
        assert_ne!(shown.servers[0].open, Some(DM));
        assert!(harness.query_by_label_contains("Calling Ann").is_some());
        connected(&mut harness);
        harness.run_steps(2);
        assert!(rings_ann(&commands(&mut sent)));
        // Once is enough until she answers.
        home(&mut harness).call(ANN, 0.0);
        harness.run_steps(2);
        assert!(!rings_ann(&commands(&mut sent)));
    }

    #[test]
    fn a_failed_join_never_rings_them() {
        let (mut harness, mut sent) = window(Vec2::new(900.0, 600.0), true);
        home(&mut harness).call(ANN, 0.0);
        harness.run_steps(2);
        // The connection failed before it was up.
        home(&mut harness).voice.end_call();
        harness.run_steps(2);
        assert!(!rings_ann(&commands(&mut sent)));
        assert!(home(&mut harness).requests.outgoing.is_empty());
    }

    #[test]
    fn calling_each_other_at_once_answers_both() {
        let (mut harness, mut sent) = window(Vec2::new(900.0, 600.0), true);
        home(&mut harness).call(ANN, 0.0);
        connected(&mut harness);
        harness.run_steps(2);
        assert!(rings_ann(&commands(&mut sent)));
        // Her call to this device found it in the room and didn't ring; then she came in.
        room(&mut harness, &[ME, ANN]);
        harness.run_steps(2);
        let shown = home(&mut harness);
        assert_eq!(
            shown.requests.outgoing[0].state,
            State::Answered(VoiceAnswer::Joining)
        );
        assert!(!shown.requests.waiting(&ANN));
        assert!(shown.voice.call.is_some());
        // She was there before this device connected: no ring at all.
        let (mut harness, mut sent) = window(Vec2::new(900.0, 600.0), true);
        home(&mut harness).call(ANN, 0.0);
        room(&mut harness, &[ME, ANN]);
        connected(&mut harness);
        harness.run_steps(2);
        assert!(!rings_ann(&commands(&mut sent)));
        assert!(!home(&mut harness).requests.waiting(&ANN));
    }

    #[test]
    fn calling_from_a_phone_call_rings_once_it_was_ended() {
        for end in [true, false] {
            let (mut harness, mut sent) = window(Vec2::new(900.0, 600.0), true);
            call::phone::dialed(&mut home(&mut harness).voice.phone);
            home(&mut harness).call(ANN, 0.0);
            harness.run_steps(2);
            // "End the phone call?" holds the call.
            assert!(home(&mut harness).requests.waiting(&ANN));
            let label = if end {
                t!("phone.leave_and_hang_up")
            } else {
                t!("common.cancel")
            };
            harness.get_by_label(label).click();
            harness.run_steps(2);
            connected(&mut harness);
            harness.run_steps(2);
            assert_eq!(rings_ann(&commands(&mut sent)), end);
            assert_eq!(home(&mut harness).requests.waiting(&ANN), end);
        }
    }

    #[test]
    fn a_call_back_is_not_hung_up_by_the_last_answer() {
        let (mut harness, _) = window(Vec2::new(900.0, 600.0), true);
        home(&mut harness).call(ANN, 0.0);
        connected(&mut harness);
        harness.run_steps(2);
        let shown = home(&mut harness);
        let id = shown.requests.outgoing[0].id;
        let now = notify::unix_now();
        shown
            .requests
            .answered(&ANN, &id, VoiceAnswer::Declined, now);
        harness.run_steps(2);
        assert!(home(&mut harness).voice.call.is_none());
        // She calls back at once and this person accepts: joining her stays.
        let shown = home(&mut harness);
        let server = shown.servers[0].address.clone();
        shown.voice.call = Some(crate::server::Call {
            server,
            channel: DM,
            state: CallState::Connecting,
            stats: Default::default(),
            can_talk: true,
            can_share_video: true,
        });
        harness.run_steps(2);
        assert!(home(&mut harness).voice.call.is_some());
    }

    #[test]
    fn a_call_not_rung_yet_never_runs_out() {
        let (mut harness, _) = window(Vec2::new(900.0, 600.0), true);
        home(&mut harness).call(ANN, 0.0);
        let shown = home(&mut harness);
        shown.requests.expire(notify::unix_now() + 3600);
        assert_eq!(shown.requests.outgoing[0].state, State::Waiting);
    }

    #[test]
    fn nobody_stays_alone_in_a_dm_room() {
        // Accepted just as Ann hung up: she never shows.
        let (mut harness, _) = window(Vec2::new(900.0, 600.0), true);
        let shown = home(&mut harness);
        if let Some(call) = &mut shown.voice.call {
            (call.channel, call.state) = (DM, CallState::Connected);
        }
        room(&mut harness, &[ME]);
        let shown = home(&mut harness);
        shown.calls_frame(100.0);
        shown.calls_frame(100.0 + ALONE - 0.5);
        assert!(shown.voice.call.is_some());
        shown.calls_frame(100.0 + ALONE);
        assert!(shown.voice.call.is_none());

        // Ann answered, but her join failed.
        let (mut harness, _) = window(Vec2::new(900.0, 600.0), true);
        home(&mut harness).call(ANN, 0.0);
        connected(&mut harness);
        room(&mut harness, &[ME]);
        let shown = home(&mut harness);
        shown.calls_frame(100.0);
        // Ringing: it waits for her.
        shown.calls_frame(100.0 + ALONE * 2.0);
        assert!(shown.voice.call.is_some());
        let id = shown.requests.outgoing[0].id;
        let now = notify::unix_now();
        shown
            .requests
            .answered(&ANN, &id, VoiceAnswer::Joining, now);
        shown.calls_frame(200.0);
        shown.calls_frame(200.0 + ALONE - 0.5);
        assert!(shown.voice.call.is_some());
        shown.calls_frame(200.0 + ALONE);
        assert!(shown.voice.call.is_none());
    }

    #[test]
    fn a_call_hangs_up_in_full_screen_too() {
        let (mut harness, _) = window(Vec2::new(900.0, 600.0), true);
        home(&mut harness).call(ANN, 0.0);
        connected(&mut harness);
        harness.run_steps(2);
        let shown = home(&mut harness);
        shown.voice.stage.whole = true;
        let id = shown.requests.outgoing[0].id;
        shown
            .requests
            .answered(&ANN, &id, VoiceAnswer::Declined, notify::unix_now());
        harness.run_steps(2);
        assert!(home(&mut harness).voice.call.is_none());
    }

    #[test]
    fn hanging_up_before_an_answer_takes_the_call_back() {
        let (mut harness, mut sent) = window(Vec2::new(900.0, 600.0), true);
        home(&mut harness).call(ANN, 0.0);
        harness.run_steps(2);
        commands(&mut sent);
        harness.get_by_label("Hang up").click();
        harness.run_steps(2);
        assert!(
            commands(&mut sent)
                .iter()
                .any(|c| matches!(c, Command::LeaveVoice))
        );
        let home = home(&mut harness);
        assert!(home.voice.call.is_none());
        assert!(home.requests.outgoing.is_empty());
    }

    #[test]
    fn a_declined_call_hangs_up() {
        let (mut harness, _) = window(Vec2::new(900.0, 600.0), true);
        home(&mut harness).call(ANN, 0.0);
        harness.run_steps(2);
        let shown = home(&mut harness);
        let id = shown.requests.outgoing[0].id;
        shown
            .requests
            .answered(&ANN, &id, VoiceAnswer::Declined, notify::unix_now());
        harness.run_steps(2);
        assert!(home(&mut harness).voice.call.is_none());
        assert!(harness.query_by_label_contains("Ann declined").is_some());
    }

    #[test]
    fn the_call_ends_once_the_other_person_left() {
        let (mut harness, _) = window(Vec2::new(900.0, 600.0), true);
        home(&mut harness).call(ANN, 0.0);
        if let Some(call) = &mut home(&mut harness).voice.call {
            call.state = CallState::Connected;
        }
        room(&mut harness, &[ME, ANN]);
        let id = home(&mut harness).requests.outgoing[0].id;
        home(&mut harness)
            .requests
            .answered(&ANN, &id, VoiceAnswer::Joining, notify::unix_now());
        harness.run_steps(2);
        // A short drop is a reconnect, not a hang-up.
        room(&mut harness, &[ME]);
        harness.run_steps(4);
        assert!(home(&mut harness).voice.call.is_some());
        room(&mut harness, &[ME, ANN]);
        harness.run_steps(2);
        room(&mut harness, &[ME]);
        // Each step is 0.05 s: past `GONE` she is gone for good.
        harness.run_steps((GONE / 0.05) as usize + 4);
        assert!(home(&mut harness).voice.call.is_none());
    }

    #[test]
    fn a_call_rings_accept_joins_the_dm_and_answers() {
        let (mut harness, mut sent) = window(Vec2::new(900.0, 600.0), true);
        ann_calls(&mut harness, 3);
        assert!(
            harness
                .query_by_label_contains("Ann is calling you")
                .is_some()
        );
        // Only Accept and Decline: no "I'll come later" for a call.
        assert!(harness.query_by_label("I'll come later").is_none());
        harness.run_steps(12);
        harness.get_by_label("Accept").click();
        harness.run_steps(2);
        assert!(
            commands(&mut sent)
                .iter()
                .any(|c| matches!(c, Command::CheckVoiceDestination { channel: DM, .. }))
        );
        let address = home(&mut harness).servers[0].address.clone();
        home(&mut harness).voice_destination(&address, [3; 32], true, 1.0);
        let commands = commands(&mut sent);
        assert!(commands.iter().any(|c| matches!(c, Command::JoinVoice(DM))));
        assert!(commands.iter().any(|c| matches!(c,
            Command::Send(Draft { voice_request: Some(VoiceRequest::Answer(id, VoiceAnswer::Joining)), .. }) if *id == [3; 32])));
        assert!(matches!(home(&mut harness).view, View::Direct(Some(ANN))));
    }

    #[test]
    fn a_call_stops_ringing_when_the_caller_hangs_up() {
        let (mut harness, _) = window(Vec2::new(900.0, 600.0), true);
        ann_calls(&mut harness, 3);
        // Not seen in the room yet: it keeps ringing.
        harness.run_steps(2);
        assert_eq!(home(&mut harness).requests.incoming.len(), 1);
        room(&mut harness, &[ANN]);
        harness.run_steps(2);
        room(&mut harness, &[]);
        harness.run_steps(2);
        assert!(home(&mut harness).requests.incoming.is_empty());
        assert!(harness.query_by_label_contains("is calling you").is_none());
    }

    #[test]
    fn calls_ring_only_from_who_this_person_allows() {
        for allow in [AllowCalls::Friends, AllowCalls::Nobody] {
            let (mut harness, _) = window(Vec2::new(900.0, 600.0), true);
            let audio = home(&mut harness).voice.audio.clone();
            let mut settings = audio.settings();
            settings.allow_calls = allow;
            audio.set_settings(settings);
            ann_calls(&mut harness, 3);
            assert!(home(&mut harness).requests.incoming.is_empty());
        }
    }

    #[test]
    fn asking_to_join_is_for_voice_channels_only() {
        let (mut harness, mut sent) = window(Vec2::new(900.0, 600.0), true);
        commands(&mut sent);
        let shown = home(&mut harness);
        if let Some(call) = &mut shown.voice.call {
            call.channel = DM;
        }
        shown.ask_to_join(0, ANN, 0.0);
        assert!(sent.try_recv().is_err());
        // A request into a DM that isn't the one it came in doesn't ring as a call.
        let ctx = harness.ctx.clone();
        let msg = Msg {
            backfilled: false,
            id: [5; 32],
            person: ANN,
            at: notify::unix_now(),
            reply_to: None,
            quoted_author: None,
            edit_of: None,
            body: Body::VoiceRequest(VoiceRequest::Ask([4; 32], notify::unix_now())),
            files: Vec::new(),
            live: None,
            sticker: None,
            replicas: Vec::new(),
            copy_files: Vec::new(),
        };
        let shown = home(&mut harness);
        shown.voice.call = None;
        shown.arrived(&ctx, 0, DM, msg);
        assert!(shown.requests.incoming.is_empty());
    }

    #[test]
    fn a_call_leaves_a_line_in_the_dm_and_a_voice_request_none() {
        let (mut harness, _) = window(Vec2::new(900.0, 600.0), true);
        let ctx = harness.ctx.clone();
        let ask = |id: u8, room: Id| Msg {
            backfilled: false,
            id: [id; 32],
            person: ANN,
            at: notify::unix_now() - 600,
            reply_to: None,
            quoted_author: None,
            edit_of: None,
            body: Body::VoiceRequest(VoiceRequest::Ask(room, 0)),
            files: Vec::new(),
            live: None,
            sticker: None,
            replicas: Vec::new(),
            copy_files: Vec::new(),
        };
        let shown = home(&mut harness);
        shown.view = View::Direct(Some(ANN));
        let server = shown.servers[0].address.clone();
        shown.apply(
            &ctx,
            crate::net::Update::Messages {
                server,
                channel: DM,
                items: vec![ask(3, [2; 32]), ask(4, DM)],
                older: false,
                page: Some((true, None)),
            },
            0.0,
        );
        harness.run_steps(4);
        assert_eq!(harness.query_all_by_label_contains("Ann called").count(), 1);
        // Calls from the history never ring.
        assert!(home(&mut harness).requests.incoming.is_empty());
    }

    #[test]
    fn call_screenshots() {
        for dark in [true, false] {
            for size in [Vec2::new(1100.0, 700.0), Vec2::new(390.0, 844.0)] {
                let (mut harness, _) = window(size, dark);
                let shown = home(&mut harness);
                shown.layout.phone = size.x < 600.0;
                shown.view = View::Direct(Some(ANN));
                shown.layout.list = false;
                shown.voice.call = None;
                harness.run_steps(4);
                shot(&mut harness, "dm-header", size, dark);
                ann_calls(&mut harness, 3);
                harness.run_steps(12);
                shot(&mut harness, "incoming", size, dark);
                home(&mut harness).requests.incoming.clear();
                home(&mut harness).call(ANN, 0.0);
                if let Some(call) = &mut home(&mut harness).voice.call {
                    call.state = CallState::Connected;
                }
                room(&mut harness, &[ME, ANN]);
                home(&mut harness).requests.outgoing.clear();
                harness.run_steps(6);
                shot(&mut harness, "in-call", size, dark);
            }
        }
    }
}
