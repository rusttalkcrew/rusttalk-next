//! The Friends view on the DM home, and doing friend things (#71).

use eframe::egui::{
    Align, Frame, Label, Layout, Margin, Panel, Rect, ScrollArea, Sense, Ui, UiBuilder, Vec2, pos2,
};
use rusttalk_core::{client::FriendSignal, presence::Presence};

use super::{
    Home, Status, View, empty, face,
    person::{self, Person},
};
use crate::{
    friends::{Act, Relation, Sort, now_ms},
    net::{Command, Draft},
    server::{Body, Channel, Directory, Id, Msg, Peer, Server},
    ui::{self, Look},
};

#[derive(Clone, Copy, Default, PartialEq)]
pub enum Tab {
    #[default]
    Online,
    All,
    Pending,
    Blocked,
}

const ROW: f32 = 52.0;
const BUTTON: Vec2 = Vec2::splat(ui::ICON_BUTTON);
/// The "Active now" column beside the list on wide windows.
const ACTIVE_WIDTH: f32 = 260.0;

impl Home {
    /// Shared servers where a friend message can go now: online, or reconnecting and
    /// keeping it until back.
    pub(super) fn reachable(&self, person: &Id) -> Vec<usize> {
        (self.shared(person).into_iter())
            .filter(|index| self.servers[*index].status.takes_messages())
            .collect()
    }

    /// Whether a friend message to them waits for a server to take it.
    pub(super) fn friend_waiting(&self, person: &Id) -> bool {
        self.friend_outbox.waiting(person)
    }

    /// Send the friend messages no server took yet that can go over the server at
    /// `index`, which just came online (after a restart too).
    pub(super) fn resend_friends(&self, index: usize) {
        let waiting: Vec<_> = self.friend_outbox.entries().cloned().collect();
        for entry in waiting {
            let Some(signal) = entry.signal() else {
                continue;
            };
            if self.reachable(&entry.person).contains(&index) {
                let draft = friend_draft(entry.person, entry.id, signal, entry.at);
                self.servers[index].send(Command::Send(draft));
            }
        }
    }

    /// Do something about someone, tell them when it concerns them, and sync it.
    pub(super) fn befriend(&mut self, person: Id, act: Act, now: f64) {
        let targets = self.reachable(&person);
        // Asking and saying yes mean nothing until they hear it; the rest works offline.
        if targets.is_empty() && matches!(act, Act::Add | Act::Accept) {
            self.toast = Some((t!("home.waiting_try_again").into(), now + 6.0));
            return;
        }
        let name = self.peer_name(&person);
        let was_blocked = self.friends.is_blocked(&person);
        // What still waits on a server, online or not, is replaced by what is said now.
        for server in &self.servers {
            server.send(Command::DropFriend(person));
        }
        if let Some(signal) = self.friends.act(person, act, &name, now_ms()) {
            self.signal(person, signal, &targets);
        }
        if self.friends.is_blocked(&person) != was_blocked {
            self.mute_voice(person, !was_blocked);
        }
        self.publish_friends();
    }

    /// Block someone: they look unfriended, and their DMs, pokes, friend requests and
    /// voice requests are dropped on this person's devices. Synced, never sent to a server.
    pub fn block(&mut self, person: Id, now: f64) {
        self.befriend(person, Act::Block, now);
    }

    pub fn unblock(&mut self, person: Id, now: f64) {
        self.befriend(person, Act::Unblock, now);
    }

    pub fn is_blocked(&self, person: &Id) -> bool {
        self.friends.is_blocked(person)
    }

    /// Their voice in calls, on this device only, as the call mixer sets it.
    fn mute_voice(&self, person: Id, muted: bool) {
        let audio = &self.voice.audio;
        let mut all = audio.mix();
        let mut mix = all.person(&person);
        mix.voice.muted = muted;
        all.set_person(&person, mix);
        audio.set_mix(all);
    }

    /// Send a friend message in the DM on each server, with one ID so the copies merge.
    fn signal(&mut self, person: Id, signal: FriendSignal, targets: &[usize]) {
        let Ok(id) = rusttalk_core::keys::random_key() else {
            tracing::warn!("no randomness for a message ID");
            return;
        };
        let at = now_ms().max(0) as u64;
        // Waits here until a server has it, over restarts too.
        self.friend_outbox.add(person, *id, signal, at);
        for index in targets {
            let draft = friend_draft(person, *id, signal, at);
            self.servers[*index].send(Command::Send(draft));
        }
    }

    /// A friend message in the DM with `peer`, live or loaded: update the list and
    /// answer it when needed. Ours were handled when sent.
    pub(super) fn friend_message(&mut self, peer: Id, msg: &Msg) {
        let Body::Friend(signal, sent) = msg.body else {
            return;
        };
        if msg.person != peer {
            return;
        }
        let name = self.peer_name(&peer);
        let answer = self
            .friends
            // Ordered by the signed send time, not the server's.
            .receive(
                peer,
                (msg.id, sent.min(i64::MAX as u64) as i64, signal),
                &name,
                now_ms(),
            );
        if let Some(answer) = answer {
            let targets = self.reachable(&peer);
            self.signal(peer, answer, &targets);
        }
        self.publish_friends();
    }

    pub(super) fn publish_friends(&mut self) {
        let edits = self.friends.edits();
        if !edits.is_empty() {
            self.net.sync(edits);
        }
    }

    /// The person's presence over every shared server: online wins, then do not
    /// disturb, then away.
    fn presence(&self, person: &Id) -> Presence {
        let seen = (self.servers.iter())
            .filter_map(|server| server.member(person))
            .map(|member| member.presence);
        seen.min_by_key(|presence| match presence {
            Presence::Online => 0,
            Presence::Dnd => 1,
            Presence::Away => 2,
            Presence::Offline => 3,
        })
        .unwrap_or(Presence::Offline)
    }

    /// Show the DM with them, making it on a shared server first when there is none.
    pub(super) fn open_dm(&mut self, person: Id, now: f64) {
        self.layout.list = false;
        if !self.replicas(&person).is_empty() {
            self.view = View::Direct(Some(person));
            return;
        }
        match self.reachable(&person).first() {
            Some(index) => self.servers[*index].send(Command::OpenDm(person)),
            None => self.toast = Some((t!("home.waiting_try_again").into(), now + 6.0)),
        }
    }

    /// Where the DM with them goes, by who this person allows to message them.
    pub(super) fn dm_sort(&self, peer: &Id) -> Sort {
        let allow = self.voice.audio.snapshot().allow_dms;
        self.friends.sort(peer, allow, self.newest_from(peer))
    }

    /// Everyone with a DM, split into the normal list and message requests, the
    /// newest message first.
    pub(super) fn dm_split(&self) -> (Vec<Id>, Vec<Id>) {
        let mut peers = self.dm_peers();
        peers.sort_by_cached_key(|peer| std::cmp::Reverse(self.dm_activity(peer)));
        let sorted = peers.into_iter().map(|peer| (peer, self.dm_sort(&peer)));
        let (mut shown, mut requests) = (Vec::new(), Vec::new());
        for (peer, sort) in sorted {
            match sort {
                Sort::Shown => shown.push(peer),
                Sort::Request => requests.push(peer),
                Sort::Hidden => {}
            }
        }
        (shown, requests)
    }

    /// When the DM last had a shown message, from either of us, on any server.
    fn dm_activity(&self, peer: &Id) -> i64 {
        let seen = (self.replicas(peer).into_iter())
            .filter_map(|(index, channel)| {
                let server = &self.servers[index].address;
                self.notify.activity.get(&(server.clone(), channel))
            })
            .map(|activity| activity.any);
        let loaded = (self.threads.get(peer).into_iter())
            .flat_map(|thread| thread.chat.messages.iter())
            .filter(|msg| msg.moves_dm())
            .map(|msg| msg.at);
        seen.chain(loaded).max().unwrap_or(0)
    }

    /// A message left the DM: where it was the newest shown one, the next newest
    /// still there orders the DM now.
    pub(super) fn dm_message_gone(&mut self, peer: Id, id: Id) {
        for (index, channel) in self.replicas(&peer) {
            let server = self.servers[index].address.clone();
            let newest = (self.threads.get(&peer)).and_then(|thread| thread.newest_shown(&server));
            self.notify.untouched(&server, channel, id, newest);
        }
    }

    /// The server time of their newest message loaded in the DM.
    fn newest_from(&self, peer: &Id) -> Option<i64> {
        let thread = self.threads.get(peer)?;
        (thread.chat.messages.iter())
            .filter(|msg| msg.person == *peer && msg.body != Body::Unreadable)
            .map(|msg| msg.at)
            .max()
    }

    /// Accept or delete their message request, here and on the other devices.
    pub(super) fn answer_request(&mut self, peer: Id, accept: bool) {
        let name = self.peer_name(&peer);
        if accept {
            self.friends.accept(peer, &name, now_ms());
        } else {
            let newest = self.newest_from(&peer);
            self.friends.dismiss(peer, newest, &name, now_ms());
            self.view = View::Direct(None);
        }
        self.publish_friends();
    }

    /// Writing to or poking someone lets their DMs in, like accepting their request,
    /// so a chat this person started never waits as a request (#876); also for
    /// conversations from before message requests existed.
    pub(super) fn wrote_to(&mut self, peer: Id, msg: &Msg) {
        let me = *self.identity.certificate.person_id();
        if msg.person != me
            || !matches!(msg.body, Body::Text(_) | Body::Poll(..) | Body::Poke(_))
            || !matches!(
                self.friends.relation(&peer),
                Relation::None | Relation::Incoming
            )
        {
            return;
        }
        let name = self.peer_name(&peer);
        if self.friends.accept(peer, &name, now_ms()) {
            self.publish_friends();
        }
    }
}

/// The top of the page: its name and, beside it on a wide window, the tabs as pills.
fn header(ui: &mut Ui, home: &mut Home) {
    let incoming = (home.friends.contacts())
        .filter(|(_, c)| c.relation == Relation::Incoming)
        .count();
    let pending = if incoming > 0 {
        t!("friends.tab_pending_count", number = incoming)
    } else {
        t!("friends.tab_pending").into()
    };
    let title = format!("👥 {}", t!("friends.title"));
    header_with(
        ui,
        &mut home.friends_tab,
        &title,
        [
            t!("status.online"),
            t!("friends.tab_all"),
            pending.as_str(),
            t!("friends.tab_blocked"),
        ],
    );
}

/// The header layout, with texts passed in so a test can use the longest language.
/// Narrow windows put the title on its own row; the tabs then start at the left.
fn header_with(ui: &mut Ui, tab: &mut Tab, title: &str, labels: [&str; 4]) {
    Panel::top("friends-title")
        .frame(Frame::new().inner_margin(Margin {
            left: 4,
            right: 4,
            top: 2,
            bottom: 10,
        }))
        .show_separator_line(true)
        .show(ui, |ui| {
            let choices = [
                (Tab::Online, labels[0]),
                (Tab::All, labels[1]),
                (Tab::Pending, labels[2]),
                (Tab::Blocked, labels[3]),
            ];
            if ui.available_width() < 560.0 {
                ui.horizontal(|ui| {
                    super::header_back(ui);
                    ui.add(Label::new(ui::title(title)));
                });
                ui.add_space(ui::SPACE_XS);
                ui::pill_tabs(ui, tab, &choices);
            } else {
                ui.horizontal_wrapped(|ui| {
                    super::header_back(ui);
                    ui.add(Label::new(ui::title(title)));
                    ui.add_space(ui::SPACE_S);
                    ui.separator();
                    ui.add_space(ui::SPACE_S);
                    ui::pill_tabs(ui, tab, &choices);
                });
            }
        });
}

/// The Friends page: tabs, and a row per person with what can be done. Wide
/// windows show who is talking now beside it.
pub fn view(ui: &mut Ui, home: &mut Home) {
    let now = ui.input(|input| input.time);
    header(ui, home);
    super::toast_line(ui, &mut home.toast);
    if home.layout.phone || ui.available_width() < 2.6 * ACTIVE_WIDTH {
        list(ui, home, now);
        return;
    }
    let area = ui.available_rect_before_wrap();
    let side = Rect::from_min_max(pos2(area.right() - ACTIVE_WIDTH, area.top()), area.max);
    let rest = Rect::from_min_max(area.min, pos2(side.left() - ui::SPACE_L, area.bottom()));
    let mut side_ui = ui.new_child(UiBuilder::new().max_rect(side));
    active_now(&mut side_ui, home);
    let mut list_ui = ui.new_child(UiBuilder::new().max_rect(rest));
    list(&mut list_ui, home, now);
    ui.allocate_rect(area, Sense::hover());
}

/// Friends talking now, one card per voice channel: who is in it and a button to join.
fn active_now(ui: &mut Ui, home: &mut Home) {
    ui.add_space(ui::SPACE_S);
    ui.label(ui::title(t!("friends.active_now")));
    ui.add_space(ui::SPACE_S);
    let mut join = None;
    let mut picked = None;
    let mut any = false;
    ScrollArea::vertical().id_salt("active now").show(ui, |ui| {
        // Only online servers: nothing there can be joined while offline.
        let online =
            (home.servers.iter().enumerate()).filter(|(_, server)| server.status == Status::Online);
        for (index, server) in online {
            // Only voice rooms the sidebar shows: a text or DM roster gets no card.
            let mut rooms: Vec<_> = (server.voice.iter())
                .filter(|(_, peers)| {
                    (peers.iter()).any(|p| home.friends.relation(&p.person) == Relation::Friend)
                })
                .filter_map(|(id, peers)| Some((server.channel(id).filter(|c| c.voice)?, peers)))
                .collect();
            rooms.sort_by_key(|(channel, _)| channel.id);
            for (channel, peers) in rooms {
                any = true;
                ui::card(ui, |ui| {
                    ui.add(Label::new(ui::bold(format!("🔊 {}", channel.name))).truncate());
                    ui.add(Label::new(ui::caption(server.name())).truncate());
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::splat(ui::SPACE_XS);
                        for peer in peers {
                            let them = peer.name(server);
                            let face = face(ui, &server.dir, &peer.person, &them, 24.0, false)
                                .interact(eframe::egui::Sense::click())
                                .on_hover_text(&them)
                                .on_hover_cursor(eframe::egui::CursorIcon::PointingHand);
                            if peer.unknown {
                                continue;
                            }
                            // Their card on a click, their menu on a right click.
                            let target = Person::in_room(
                                &home.friends,
                                &home.voice,
                                server,
                                peer.person,
                                Some(channel.id),
                            );
                            if let Some(pick) = person::interact(ui, &face, &target) {
                                picked = Some((index, peer.person, pick));
                            }
                        }
                    });
                    if !home.voice.in_call(server, &channel.id) && can_join(server, channel, peers)
                    {
                        ui.add_space(ui::SPACE_XS);
                        let label = format!("📞 {}", t!("call.join_voice"));
                        if ui::primary(ui, &label).clicked() {
                            join = Some((index, channel.id));
                        }
                    }
                });
                ui.add_space(ui::SPACE_S);
            }
        }
        if !any {
            ui.weak(t!("friends.active_empty"));
        }
    });
    if let Some((index, channel)) = join {
        crate::call::join(home, index, channel);
    }
    if let Some((index, who, pick)) = picked {
        let now = ui.input(|input| input.time);
        person::apply(home, index, who, pick, now);
    }
}

/// Whether Join could work: not in a timeout, and room left unless you manage channels.
/// A click leaves your current call first, so a known refusal must not offer it.
fn can_join(server: &Server, channel: &Channel, peers: &[Peer]) -> bool {
    if server.timed_out().is_some() {
        return false;
    }
    let perms = server.dir.perms;
    if channel.member_limit == 0 || perms.owner || perms.admin || perms.manage_channels {
        return true;
    }
    // Like the server, your own other devices don't count.
    let others = (peers.iter()).filter(|p| p.person != server.dir.me).count();
    others < channel.member_limit as usize
}

/// The search and the people of the open tab.
fn list(ui: &mut Ui, home: &mut Home, now: f64) {
    ui.add_space(ui::SPACE_S);
    let search = ui.add(
        ui::field(&mut home.friends_search)
            .hint_text(t!("friends.search"))
            .desired_width(f32::INFINITY),
    );
    search.widget_info(|| {
        eframe::egui::WidgetInfo::labeled(
            eframe::egui::accesskit::Role::SearchInput,
            true,
            t!("friends.search"),
        )
    });
    ui.add_space(ui::SPACE_S);
    let tab = home.friends_tab;
    let query = home.friends_search.trim().to_lowercase();
    let mut people: Vec<(Id, Relation, String)> = (home.friends.contacts())
        .filter(|(person, contact)| match tab {
            Tab::Online => {
                contact.relation == Relation::Friend && home.presence(person) != Presence::Offline
            }
            Tab::All => contact.relation == Relation::Friend,
            Tab::Pending => {
                matches!(contact.relation, Relation::Incoming | Relation::Outgoing)
            }
            Tab::Blocked => contact.relation == Relation::Blocked,
        })
        .map(|(person, contact)| {
            let name = match home.dm_server(person) {
                Some(_) => home.peer_name(person),
                None if !contact.name.is_empty()
                    && !rusttalk_core::names::contains_link(&contact.name) =>
                {
                    contact.name.clone()
                }
                None => home.peer_name(person),
            };
            (*person, contact.relation, name)
        })
        .collect();
    people.retain(|(_, _, name)| name.to_lowercase().contains(&query));
    if !people.is_empty() {
        let tab_name = match tab {
            Tab::Online => t!("status.online"),
            Tab::All => t!("friends.tab_all"),
            Tab::Pending => t!("friends.tab_pending"),
            Tab::Blocked => t!("friends.tab_blocked"),
        };
        ui.horizontal(|ui| {
            ui.add_space(ui::SPACE_XS);
            ui::caption_label(ui, &format!("{tab_name} — {}", people.len()));
        });
    }
    if people.is_empty() {
        let hint = match tab {
            _ if !query.is_empty() => t!("settings.nothing_found"),
            Tab::Online => t!("friends.empty_online"),
            Tab::All => t!("friends.empty_all"),
            Tab::Pending => t!("friends.empty_pending"),
            Tab::Blocked => t!("friends.empty_blocked"),
        };
        empty(ui, t!("friends.title"), hint);
        return;
    }
    let mut todo = None;
    let mut card = None;
    let none = Directory::default();
    ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
        for (person, relation, name) in &people {
            let presence = home.presence(person);
            let caption = match relation {
                Relation::Incoming => t!("friends.wants"),
                // Not "sent" while it waits for their key somewhere.
                Relation::Outgoing if home.friend_waiting(person) => t!("friends.waiting"),
                Relation::Outgoing => t!("friends.sent"),
                Relation::Blocked => t!("friends.tab_blocked"),
                _ => match presence {
                    Presence::Online => t!("status.online"),
                    Presence::Away => t!("status.away"),
                    Presence::Dnd => t!("status.dnd"),
                    Presence::Offline => t!("friends.offline"),
                },
            };
            let dir = home
                .dm_server(person)
                .map_or(&none, |i| &home.servers[i].dir);
            ui::right_row(ui, ROW, |ui| {
                let button = |ui: &mut Ui, glyph: &str, tip: &str| {
                    ui::icon_button(ui, glyph, tip, Look::Plain, BUTTON).clicked()
                };
                match relation {
                    Relation::Friend => {
                        let more =
                            ui::icon_button(ui, "…", t!("friends.more"), Look::Plain, BUTTON);
                        ui::menu(&more, |m| {
                            if m.item("👋", t!("friends.remove")).clicked() {
                                todo = Some((*person, Some(Act::Remove)));
                            }
                            if m.danger("🚫", t!("friends.block")).clicked() {
                                todo = Some((*person, Some(Act::Block)));
                            }
                        });
                        if button(ui, "💬", t!("home.message")) {
                            todo = Some((*person, None));
                        }
                    }
                    Relation::Incoming => {
                        if button(ui, "✖", t!("friends.decline")) {
                            todo = Some((*person, Some(Act::Decline)));
                        }
                        if button(ui, "✔", t!("friends.accept")) {
                            todo = Some((*person, Some(Act::Accept)));
                        }
                    }
                    Relation::Outgoing => {
                        if button(ui, "✖", t!("friends.cancel_request")) {
                            todo = Some((*person, Some(Act::Cancel)));
                        }
                    }
                    Relation::Blocked => {
                        if ui::secondary(ui, t!("friends.unblock")).clicked() {
                            todo = Some((*person, Some(Act::Unblock)));
                        }
                    }
                    Relation::None => {}
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let row = ui::row_button(ui, ROW - 4.0, name, |ui| {
                        face(ui, dir, person, name, 34.0, *relation == Relation::Friend);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            ui.add(Label::new(ui::bold(name)).truncate());
                            ui.add(Label::new(ui::caption(caption)).truncate());
                        });
                    });
                    // Their profile card, as on a server you share.
                    if let Some(index) = home
                        .dm_server(person)
                        .filter(|i| home.servers[*i].member(person).is_some())
                    {
                        let target = Person::of(home, &home.servers[index], *person);
                        if let Some(pick) = person::interact(ui, &row, &target) {
                            card = Some((index, *person, pick));
                        }
                    }
                });
            });
            ui.separator();
        }
    });
    if let Some((index, person, pick)) = card {
        person::apply(home, index, person, pick, now);
    }
    match todo {
        Some((person, Some(act))) => home.befriend(person, act, now),
        Some((person, None)) => home.open_dm(person, now),
        None => {}
    }
}

/// What the card on top of a DM asks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Card {
    Friend(Act),
    /// Accept or delete a message request.
    Request(bool),
}

/// The card above a DM with someone who asked to be friends, or a message request,
/// with their pokes waiting in it (note and time, newest first; the chat doesn't
/// draw pokes). Returns what the person picked.
pub fn dm_card(
    ui: &mut Ui,
    relation: Relation,
    request: bool,
    name: &str,
    pokes: &[(String, i64)],
) -> Option<Card> {
    let (text, buttons) = match relation {
        Relation::Incoming => (
            t!("friends.card_request", name = name),
            vec![
                (t!("friends.accept"), Card::Friend(Act::Accept)),
                (t!("friends.decline"), Card::Friend(Act::Decline)),
            ],
        ),
        _ if request => (
            t!("friends.card_stranger", name = name),
            vec![
                (t!("friends.accept"), Card::Request(true)),
                (t!("friends.delete_request"), Card::Request(false)),
                // Blocking as #667 grows it; `Act::Block` is the one place it starts.
                (t!("friends.block"), Card::Friend(Act::Block)),
            ],
        ),
        _ => return None,
    };
    let mut picked = None;
    ui.add_space(ui::SPACE_S);
    ui::card(ui, |ui| {
        ui.add(Label::new(text).wrap());
        for (note, at) in pokes {
            ui.add_space(ui::SPACE_S);
            let title = format!("👉 {}", t!("pokes.poked_you", name = name));
            ui.add(Label::new(ui::bold(title)).wrap());
            if !note.trim().is_empty() {
                ui.add(Label::new(crate::emoji::text(note)).wrap());
            }
            ui.add(Label::new(ui::caption(super::time(*at))).wrap());
        }
        ui.add_space(ui::SPACE_S);
        ui.horizontal_wrapped(|ui| {
            for (index, (label, card)) in buttons.into_iter().enumerate() {
                let button = match card {
                    _ if index == 0 => ui::primary(ui, label),
                    Card::Friend(Act::Block) => ui::danger(ui, label),
                    _ => ui::secondary(ui, label),
                };
                if button.clicked() {
                    picked = Some(card);
                }
            }
        });
    });
    ui.add_space(ui::SPACE_S);
    picked
}

/// The friend items of a person's menu, after a separator.
pub fn menu_items(m: &mut ui::Menu, relation: Relation) -> Option<Act> {
    m.separator();
    let (icon, label, act) = match relation {
        Relation::None => ("➕", t!("friends.add"), Act::Add),
        Relation::Incoming => ("✔", t!("friends.accept_request"), Act::Accept),
        Relation::Outgoing => ("✖", t!("friends.cancel_friend_request"), Act::Cancel),
        Relation::Friend => ("👋", t!("friends.remove"), Act::Remove),
        Relation::Blocked => ("🚫", t!("friends.unblock"), Act::Unblock),
    };
    let mut picked = m.item(icon, label).clicked().then_some(act);
    if relation != Relation::Blocked && m.danger("🚫", t!("friends.block")).clicked() {
        picked = Some(Act::Block);
    }
    picked
}

/// Whether a friend message shows in the chat; answers nobody needs to see don't.
pub fn shown(signal: FriendSignal) -> bool {
    matches!(signal, FriendSignal::Request | FriendSignal::Accept)
}

/// The line a shown friend message has in the chat.
pub fn line(signal: FriendSignal, name: &str) -> String {
    match signal {
        FriendSignal::Accept => t!("friends.line_accept", name = name),
        _ => t!("friends.line_request", name = name),
    }
}

/// A friend message to `person`: the same ID on every server and every try.
fn friend_draft(person: Id, id: Id, signal: FriendSignal, at: u64) -> Draft {
    Draft {
        forum_post: false,
        queued: Default::default(),
        id,
        channel: [0; 32],
        peer: Some(person),
        text: String::new(),
        reply_to: None,
        edit_of: None,
        revision: 0,
        files: Vec::new(),
        sensitive: false,
        keep: Vec::new(),
        sticker: None,
        friend: Some((signal, at)),
        poke: false,
        poll: None,
        voice_request: None,
        preview: None,
        inline: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use egui_kittest::{Harness, kittest::Queryable};

    use super::*;

    /// The real header, with the longest Dutch labels, on a 390 pt phone: the title
    /// gets its own row and every tab starts at the left and stays on screen.
    #[test]
    fn header_tabs_fit_a_phone_in_dutch() {
        let h = Harness::builder()
            .with_size(Vec2::new(390.0, 200.0))
            .with_context_setup(ui::install)
            .build_ui(|ui| {
                let mut tab = Tab::Online;
                header_with(
                    ui,
                    &mut tab,
                    "👥 Vrienden",
                    ["Online", "Alle", "In afwachting (10)", "Geblokkeerd"],
                );
            });
        let tabs: Vec<_> = h
            .get_all_by_role(egui::Role::Tab)
            .map(|tab| tab.rect())
            .collect();
        assert_eq!(tabs.len(), 4);
        for tab in &tabs {
            assert!(
                tab.left() >= 0.0 && tab.right() <= 390.0,
                "{tab:?} runs off a 390 pt phone"
            );
        }
        assert!(
            tabs[0].left() < 20.0,
            "tabs start at the left: {:?}",
            tabs[0]
        );
    }
}
