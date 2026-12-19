//! The quick switcher: Ctrl+K (Cmd+K on macOS), or the search button on phones,
//! opens one box that finds people, channels, servers and Settings pages and jumps
//! there. Settings only show once something is typed.
//! It searches only what this device already has; nothing is asked of a server.
//! Each kind of result is one `Kind`: a new kind is a variant, its `entries` and,
//! in `picture`, how its rows look.

use std::{
    collections::{HashSet, VecDeque},
    rc::Rc,
};

use eframe::egui::{self, Align2, FontId, Key, Label, Modifiers, Rect, Ui, Vec2, accesskit::Role};

use super::{Home, Tab, View, avatar, channel_icon, face, paint_hovered};
use crate::{
    friends::Relation,
    server::{ChannelKind, Id},
    ui,
};

/// Recent picks kept, shown while the box is empty.
const RECENT: usize = 5;
/// Results per kind, so one kind can't push the others out of sight.
const PER_KIND: usize = 6;
/// A row, at least a finger's tap on a touch screen.
const ROW: f32 = if ui::TOUCH { ui::TOUCH_TARGET } else { 36.0 };
/// How wide the switcher grows on a roomy window.
const WIDTH: f32 = 560.0;
const PICTURE: f32 = 24.0;
/// The most of a row a channel's server name takes, so the channel keeps its name.
const DETAIL_SHARE: f32 = 0.4;

#[derive(Default)]
pub struct Switcher {
    pub(super) open: bool,
    /// Just opened: the search box takes the keyboard.
    opening: bool,
    query: String,
    /// The highlighted result, counted over all groups.
    selected: usize,
    /// Newest first; this session only.
    recent: VecDeque<Target>,
    /// The results last shown, with what they were made from.
    cache: Option<Cache>,
}

struct Cache {
    query: String,
    recent: VecDeque<Target>,
    /// What the results were made from: see `made_from`.
    made_from: u64,
    groups: Rc<[Group]>,
}

impl Switcher {
    pub fn open(&mut self) {
        *self = Self {
            open: true,
            opening: true,
            recent: std::mem::take(&mut self.recent),
            ..Self::default()
        };
    }

    /// The results for what is typed: kept from an earlier frame while nothing they
    /// are made from changed, since a big server makes them slow to build.
    fn results(&mut self, home: &Home) -> Rc<[Group]> {
        let made_from = made_from(home);
        if let Some(cache) = &self.cache
            && cache.query == self.query
            && cache.recent == self.recent
            && cache.made_from == made_from
        {
            return cache.groups.clone();
        }
        let groups: Rc<[Group]> = results(home, &self.query, &self.recent).into();
        self.cache = Some(Cache {
            query: self.query.clone(),
            recent: self.recent.clone(),
            made_from,
            groups: groups.clone(),
        });
        groups
    }
}

/// A hash of what the results are made from: the servers, their member lists
/// and channels, the DMs and who is blocked. Cheap next to the results themselves,
/// so a change (a block on another device too) shows on the next frame.
fn made_from(home: &Home) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = std::hash::DefaultHasher::new();
    for server in &home.servers {
        server.address.hash(&mut hash);
        server.name().hash(&mut hash);
        server.dir.members.generation().hash(&mut hash);
        server.names.len().hash(&mut hash);
        for channel in server.dir.categories.iter().flat_map(|c| &c.channels) {
            (
                channel.id,
                &channel.name,
                channel.voice,
                channel.page,
                channel.forum,
            )
                .hash(&mut hash);
        }
    }
    home.dm_split().hash(&mut hash);
    for (person, _) in home.friends.contacts() {
        home.friends
            .is_blocked(person)
            .then_some(person)
            .hash(&mut hash);
    }
    hash.finish()
}

/// Where a result goes.
#[derive(Clone, PartialEq)]
pub enum Target {
    /// The DM with them, started when there is none.
    Person(Id),
    /// A channel on the server at this address.
    Channel(url::Url, Id),
    /// The server at this address.
    Server(url::Url),
    /// A Settings page, by its name or the name of one of its options.
    Setting(Tab, &'static str),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    People,
    Channels,
    Servers,
    Settings,
}

impl Kind {
    const ALL: [Self; 4] = [Self::People, Self::Channels, Self::Servers, Self::Settings];

    fn title(self) -> &'static str {
        match self {
            Self::People => t!("switcher.people"),
            Self::Channels => t!("switcher.channels"),
            Self::Servers => t!("switcher.servers"),
            Self::Settings => t!("settings.title"),
        }
    }

    /// Everything of this kind, in the order to show it before any typing; only the
    /// channels of `only`'s kind. With a `limit`, people stop once there are that many
    /// and the `recent` ones are found.
    fn entries(
        self,
        home: &Home,
        only: Option<Only>,
        limit: Option<usize>,
        recent: &VecDeque<Target>,
    ) -> Vec<Entry> {
        match self {
            Self::People => people(home, limit, recent),
            Self::Channels => channels(home, only),
            Self::Servers => servers(home),
            Self::Settings => settings(),
        }
    }
}

#[derive(Clone)]
struct Entry {
    target: Target,
    label: String,
    /// Beside the label: shared servers, the channel's server or the Settings page.
    detail: String,
    /// The glyph before a channel's name, or a Settings page's icon.
    icon: &'static str,
    /// What a setting's help line says, found by too but counted less.
    help: &'static str,
}

/// A titled group of results.
struct Group {
    title: &'static str,
    entries: Vec<Entry>,
}

/// People with a DM first, then the members of every server, once each; never
/// this person, nor anyone they blocked. With a `limit`, only that many and the
/// `recent` ones: names are looked up per person, which adds up on big servers.
fn people(home: &Home, limit: Option<usize>, recent: &VecDeque<Target>) -> Vec<Entry> {
    let me = *home.identity.certificate.person_id();
    let (dms, requests) = home.dm_split();
    let mut seen: HashSet<Id> = home.servers.iter().map(|s| s.dir.me).collect();
    seen.insert(me);
    let members = (home.servers.iter())
        .flat_map(|server| server.dir.members.iter())
        .filter(|member| home.friends.relation(&member.person) != Relation::Blocked)
        .map(|member| member.person);
    let entry = |person: Id| Entry {
        label: home.peer_name(&person),
        detail: home.shared_names(&person),
        target: Target::Person(person),
        icon: "",
        help: "",
    };
    let mut entries = Vec::new();
    if limit.is_some() {
        // Looked up one by one: searching every member for someone who left or was
        // blocked would read a whole big server.
        for target in recent {
            let Target::Person(person) = target else {
                continue;
            };
            let known = dms.contains(person)
                || requests.contains(person)
                || home.servers.iter().any(|s| s.member(person).is_some());
            if known && !home.friends.is_blocked(person) && seen.insert(*person) {
                entries.push(entry(*person));
            }
        }
    }
    let more = limit.unwrap_or(usize::MAX);
    let rest = (dms.iter().chain(&requests).copied().chain(members)).filter(|p| seen.insert(*p));
    entries.extend(rest.take(more).map(entry));
    entries
}

/// Every channel of every server, as its channel list shows them: the server only
/// sends the channels this person may read. `#` keeps the text channels, `!` the
/// voice ones.
fn channels(home: &Home, only: Option<Only>) -> Vec<Entry> {
    let kind = match only {
        Some(Only::Text) => Some(ChannelKind::Text),
        Some(Only::Voice) => Some(ChannelKind::Voice),
        _ => None,
    };
    let mut entries = Vec::new();
    for server in &home.servers {
        let channels = server.dir.categories.iter().flat_map(|c| &c.channels);
        for channel in channels.filter(|c| kind.is_none_or(|kind| ChannelKind::of(c) == kind)) {
            entries.push(Entry {
                target: Target::Channel(server.address.clone(), channel.id),
                label: channel.name.clone(),
                detail: server.name().to_owned(),
                icon: channel_icon(channel),
                help: "",
            });
        }
    }
    entries
}

/// The pages of Settings, then every option on them; each opens its page, and an
/// option is scrolled to and lit up there (#856).
fn settings() -> Vec<Entry> {
    let groups = crate::settings::groups(false);
    let pages: Vec<_> = groups.iter().flat_map(|group| &group.pages).collect();
    let mut entries: Vec<Entry> = (pages.iter())
        .map(|page| Entry {
            target: Target::Setting(page.id, page.label),
            label: page.label.to_owned(),
            detail: t!("settings.title").to_owned(),
            icon: page.icon,
            help: "",
        })
        .collect();
    for (tab, label, help) in options(crate::settings::PHONE) {
        if let Some(page) = pages.iter().find(|page| page.id == tab) {
            entries.push(Entry {
                target: Target::Setting(tab, label),
                label: label.to_owned(),
                detail: page.label.to_owned(),
                icon: page.icon,
                help,
            });
        }
    }
    entries
}

/// Every option of each Settings page, by the title its row or section shows, with its
/// help line to be found by too. Phones have no desktop notification switches.
/// `every_setting_can_be_found` fails when a page draws one that isn't here.
pub(super) fn options(phone: bool) -> Vec<(Tab, &'static str, &'static str)> {
    let mut options = vec![
        (Tab::Profile, t!("settings.profile"), ""),
        (
            Tab::Profile,
            t!("settings.picture"),
            t!("settings.picture_help"),
        ),
        (Tab::Profile, t!("settings.name"), t!("settings.name_help")),
        (Tab::Profile, t!("settings.bio"), t!("settings.bio_help")),
        (Tab::Profile, t!("settings.banner"), ""),
        (
            Tab::Profile,
            t!("settings.guestbook"),
            t!("settings.guestbook_help"),
        ),
        (
            Tab::Profile,
            t!("settings.local_time"),
            t!("settings.local_time_help"),
        ),
        (Tab::Profile, t!("settings.your_id"), ""),
        (Tab::Privacy, t!("home.direct_messages"), ""),
        (Tab::Privacy, t!("friends.blocked_section"), ""),
        (Tab::Privacy, t!("home.member_lists"), ""),
        (
            Tab::Privacy,
            t!("home.hide_offline"),
            t!("home.hide_offline_help"),
        ),
        (Tab::Privacy, t!("sensitive.section"), ""),
        (
            Tab::Privacy,
            t!("sensitive.blur_marked"),
            t!("sensitive.blur_marked_help"),
        ),
        (
            Tab::Privacy,
            t!("sensitive.detect"),
            t!("sensitive.detect_help"),
        ),
        (
            Tab::Privacy,
            t!("sensitive.nsfw"),
            t!("sensitive.nsfw_help"),
        ),
        (
            Tab::Privacy,
            t!("sensitive.show_all"),
            t!("sensitive.show_all_help"),
        ),
        (Tab::Privacy, t!("home.photo_details"), ""),
        (Tab::Privacy, t!("previews.section"), ""),
        (
            Tab::Privacy,
            t!("previews.create"),
            t!("previews.create_help"),
        ),
        (Tab::Privacy, t!("phone.privacy_section"), ""),
        (
            Tab::Privacy,
            t!("phone.always_share"),
            t!("phone.always_share_help"),
        ),
        (Tab::Privacy, t!("home.server_directory"), ""),
        (
            Tab::Privacy,
            t!("home.directory_address"),
            t!("home.directory_address_help"),
        ),
        (
            Tab::Privacy,
            t!("home.certificate_fingerprint"),
            t!("home.certificate_fingerprint_help"),
        ),
        (Tab::Privacy, t!("keys.section"), ""),
        (Tab::Devices, t!("settings.this_device"), ""),
        (Tab::Devices, t!("settings.other_devices"), ""),
        (Tab::Devices, t!("page.danger_zone"), ""),
        (
            Tab::Devices,
            t!("settings.sign_out_device"),
            t!("settings.sign_out_device_help"),
        ),
        (Tab::Appearance, t!("settings.language"), ""),
        (
            Tab::Appearance,
            t!("settings.app_language"),
            t!("settings.language_help"),
        ),
        (
            Tab::Appearance,
            t!("settings.clock"),
            t!("settings.clock_help"),
        ),
        (Tab::Appearance, t!("settings.mode"), ""),
        (Tab::Appearance, t!("settings.dark_theme"), ""),
        (Tab::Appearance, t!("settings.light_theme"), ""),
        (
            Tab::Appearance,
            t!("settings.accent"),
            t!("settings.accent_help"),
        ),
        (Tab::Appearance, t!("settings.layout"), ""),
        (
            Tab::Appearance,
            t!("settings.server_tree"),
            t!("settings.server_tree_help"),
        ),
        (
            Tab::Appearance,
            t!("settings.server_list"),
            t!("settings.server_list_help"),
        ),
        (
            Tab::Appearance,
            t!("settings.slim_servers"),
            t!("settings.slim_servers_help"),
        ),
        (
            Tab::Appearance,
            t!("settings.compact_messages"),
            t!("settings.compact_messages_help"),
        ),
        (
            Tab::Appearance,
            t!("settings.show_you"),
            t!("settings.show_you_help"),
        ),
        (Tab::Appearance, t!("settings.motion"), ""),
        (
            Tab::Appearance,
            t!("settings.animated_emoji"),
            t!("settings.animated_emoji_help"),
        ),
        (Tab::Voice, t!("call.devices"), ""),
        (Tab::Voice, t!("call.microphone"), ""),
        (Tab::Voice, t!("call.speakers"), ""),
        (Tab::Voice, t!("call.volume"), ""),
        (Tab::Voice, t!("call.voices"), ""),
        (Tab::Voice, t!("call.shared_audio"), ""),
        (Tab::Voice, t!("call.app_sounds"), ""),
        (Tab::Voice, t!("call.input_mode"), ""),
        (Tab::Voice, t!("call.push_to_talk"), ""),
        (
            Tab::Voice,
            t!("call.auto_threshold"),
            t!("call.auto_threshold_help"),
        ),
        (Tab::Voice, t!("call.voice_processing"), ""),
        (Tab::Voice, t!("call.echo"), t!("call.echo_help")),
        (Tab::Voice, t!("call.noise"), t!("call.noise_help")),
        (Tab::Voice, t!("call.ai_noise"), ""),
        (Tab::Voice, t!("call.gain"), t!("call.gain_help")),
        (Tab::Voice, t!("call.mic_hint"), t!("call.mic_hint_help")),
        (Tab::Video, t!("camera.camera"), ""),
        (Tab::Video, t!("call.quality"), t!("camera.quality_help")),
        (
            Tab::Video,
            t!("call.frame_rate"),
            t!("camera.frame_rate_help"),
        ),
        (Tab::Video, t!("camera.preview"), ""),
        (Tab::Shortcuts, t!("hotkeys.section"), ""),
        (Tab::Network, t!("route.status_section"), ""),
        (Tab::Network, t!("route.connection_section"), ""),
        (Tab::Network, t!("route.privacy_section"), ""),
        (Tab::Notifications, t!("settings.desktop_notifications"), ""),
        (
            Tab::Notifications,
            t!("settings.sound"),
            t!("settings.sound_help"),
        ),
        (
            Tab::Notifications,
            t!("settings.unfocused_only"),
            t!("settings.unfocused_only_help"),
        ),
        (Tab::Notifications, t!("sounds.section"), ""),
        (Tab::Notifications, t!("sounds.enabled"), ""),
        (Tab::Notifications, t!("sounds.volume"), ""),
        (
            Tab::Notifications,
            t!("sounds.voice"),
            t!("sounds.voice_help"),
        ),
        (
            Tab::Notifications,
            t!("sounds.ringtone"),
            t!("sounds.ringtone_help"),
        ),
        (Tab::Notifications, t!("call_window.section"), ""),
        (Tab::Notifications, t!("call_window.bar"), ""),
        (
            Tab::Notifications,
            t!("call_window.corner"),
            t!("call_window.corner_help"),
        ),
        (Tab::Notifications, t!("settings.servers_and_channels"), ""),
        (
            Tab::Updates,
            t!("update.automatic"),
            t!("update.automatic_help"),
        ),
        (
            Tab::Updates,
            t!("update.interval"),
            t!("update.interval_help"),
        ),
        (
            Tab::Updates,
            t!("update.address"),
            t!("update.address_help"),
        ),
    ];
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    options.extend([
        (Tab::Phone, t!("phone.account"), ""),
        (Tab::Phone, t!("phone.server"), t!("phone.server_help")),
        (Tab::Phone, t!("phone.user"), ""),
        (Tab::Phone, t!("phone.password"), ""),
        (
            Tab::Phone,
            t!("phone.caller_name"),
            t!("phone.caller_name_help"),
        ),
    ]);
    // Rows the pages draw from a list, found from that list.
    let sites = crate::previews::PROVIDERS
        .iter()
        .map(|site| (Tab::Privacy, site.name(), ""));
    let shortcuts = (crate::hotkeys::Action::ALL.iter())
        .map(|action| (Tab::Shortcuts, action.label(), action.help()));
    let sounds = (crate::sounds::Cue::ALL.iter()).map(|cue| (Tab::Notifications, cue.label(), ""));
    options.extend(sites.chain(shortcuts).chain(sounds));
    let desktop_only = [
        t!("settings.desktop_notifications"),
        t!("settings.unfocused_only"),
        t!("call_window.section"),
        t!("call_window.bar"),
        t!("call_window.corner"),
    ];
    options.retain(|(_, label, _)| !(phone && desktop_only.contains(label)));
    options
}

/// Every server this device is on.
fn servers(home: &Home) -> Vec<Entry> {
    (home.servers.iter())
        .map(|server| Entry {
            target: Target::Server(server.address.clone()),
            label: server.name().to_owned(),
            detail: String::new(),
            icon: "",
            help: "",
        })
        .collect()
}

/// How well `query` matches `text`, ignoring case and the spaces typed; `None`
/// when it doesn't. The query in one piece beats one spread over the text; within
/// each, at the start beats at a word start beats anywhere, and earlier and
/// tighter beats later and looser.
fn score(query: &str, text: &str) -> Option<u32> {
    let query: Vec<char> = (query.chars().flat_map(char::to_lowercase))
        .filter(|c| !c.is_whitespace())
        .collect();
    if query.is_empty() {
        return Some(0);
    }
    let text: Vec<char> = text.chars().flat_map(char::to_lowercase).collect();
    let word_start = |at: usize| at == 0 || !text[at - 1].is_alphanumeric();
    if let Some(at) = text.windows(query.len()).position(|piece| piece == query) {
        let exact = if text.len() == query.len() { 400 } else { 0 };
        let start = if at == 0 {
            300
        } else if word_start(at) {
            200
        } else {
            0
        };
        return Some(10_000 + exact + start - at.min(99) as u32);
    }
    // Each typed letter in order: letters that follow each other or start a word
    // count more. A jump to a word start is free ("vp" for "voice processing");
    // other gaps count against it, and too many make it no match at all, so a few
    // letters don't match every long text that happens to contain them.
    let mut total: i64 = 0;
    let mut gaps = 0;
    let mut last: Option<usize> = None;
    for wanted in &query {
        let from = last.map_or(0, |at| at + 1);
        let at = from + text[from..].iter().position(|c| c == wanted)?;
        total += 10;
        if word_start(at) {
            total += 15;
        } else if let Some(before) = last {
            if before + 1 == at {
                total += 20;
            } else {
                gaps += at - before - 1;
            }
        } else {
            gaps += at.min(20);
        }
        last = Some(at);
    }
    if gaps > 2 * query.len() {
        return None;
    }
    Some((total - gaps as i64).clamp(1, 9_999) as u32)
}

/// What to show for `query`: with an empty box the recent picks, then the start of
/// each kind; else the matches of each kind, the kind with the best match first.
/// Settings are found, not listed: only once something is typed, even when recent.
fn rank(kinds: Vec<(Kind, Vec<Entry>)>, query: &str, recent: &VecDeque<Target>) -> Vec<Group> {
    if query.trim().is_empty() {
        let all: Vec<&Entry> = (kinds.iter())
            .filter(|(kind, _)| *kind != Kind::Settings)
            .flat_map(|(_, entries)| entries)
            .collect();
        let recent: Vec<Entry> = (recent.iter())
            .filter_map(|target| all.iter().find(|entry| entry.target == *target))
            .map(|entry| (*entry).clone())
            .collect();
        let mut groups = Vec::new();
        for (kind, entries) in &kinds {
            if *kind == Kind::Settings {
                continue;
            }
            let entries: Vec<Entry> = (entries.iter())
                .filter(|entry| !recent.iter().any(|r| r.target == entry.target))
                .take(PER_KIND)
                .cloned()
                .collect();
            groups.push(Group {
                title: kind.title(),
                entries,
            });
        }
        if !recent.is_empty() {
            groups.insert(
                0,
                Group {
                    title: t!("switcher.recent"),
                    entries: recent,
                },
            );
        }
        groups.retain(|group| !group.entries.is_empty());
        return groups;
    }
    let mut ranked: Vec<(u32, Group)> = Vec::new();
    for (kind, entries) in kinds {
        let mut found: Vec<(u32, Entry)> = (entries.into_iter())
            .filter_map(|entry| {
                // The label counts most; a match that needs the detail (the server,
                // the page) counts half.
                let both = format!("{} {}", entry.label, entry.detail);
                // A setting's help line counts a third: "smaller" finds the slim list.
                let help = score(query, entry.help).map(|score| score / 3);
                let score = (score(query, &entry.label))
                    .max(score(query, &both).map(|score| score / 2))
                    .max(help)?;
                Some((score, entry))
            })
            .collect();
        // Stable: equal matches keep their order, people with a DM first.
        found.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        found.truncate(PER_KIND);
        if let Some(best) = found.first().map(|(score, _)| *score) {
            let group = Group {
                title: kind.title(),
                entries: found.into_iter().map(|(_, entry)| entry).collect(),
            };
            ranked.push((best, group));
        }
    }
    ranked.sort_by_key(|(best, _)| std::cmp::Reverse(*best));
    ranked.into_iter().map(|(_, group)| group).collect()
}

/// What a symbol at the start narrows the search to.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Only {
    People,
    Text,
    Voice,
    Servers,
}

/// The symbols, as the hint under the results shows them.
const NARROW: [(char, Only); 4] = [
    ('@', Only::People),
    ('#', Only::Text),
    ('!', Only::Voice),
    ('*', Only::Servers),
];

/// The narrowing a query starts with, and the rest of it.
fn narrow(query: &str) -> (Option<Only>, &str) {
    let query = query.trim_start();
    let mut chars = query.chars();
    match chars
        .next()
        .and_then(|c| NARROW.iter().find(|(symbol, _)| *symbol == c))
    {
        Some((_, only)) => (Some(*only), chars.as_str()),
        None => (None, query),
    }
}

fn results(home: &Home, query: &str, recent: &VecDeque<Target>) -> Vec<Group> {
    let (only, query) = narrow(query);
    // An empty box shows only the start of each kind, past the recent picks.
    let limit = query.trim().is_empty().then_some(PER_KIND + RECENT);
    let kinds = (Kind::ALL.into_iter())
        .filter(|kind| match only {
            None => true,
            Some(Only::People) => *kind == Kind::People,
            Some(Only::Text | Only::Voice) => *kind == Kind::Channels,
            Some(Only::Servers) => *kind == Kind::Servers,
        })
        .map(|kind| (kind, kind.entries(home, only, limit, recent)))
        .collect();
    rank(kinds, query, recent)
}

/// One result: its picture, its name in bold and what it is beside it; a
/// channel's or page's place on the right.
fn result_row(ui: &mut Ui, home: &Home, entry: &Entry) -> egui::Response {
    ui::row_button(ui, ROW, &entry.label, |ui| {
        picture(ui, home, entry);
        ui.add_space(ui::SPACE_XS);
        let label = match entry.target {
            Target::Channel(..) => format!("{} {}", entry.icon, entry.label),
            _ => entry.label.clone(),
        };
        let inline = matches!(entry.target, Target::Person(_));
        let right = (!inline).then_some(&entry.detail);
        if let Some(detail) = right {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(ui::SPACE_S);
                let most = Vec2::new(ui.available_width() * DETAIL_SHARE, ROW);
                let right = egui::Layout::right_to_left(egui::Align::Center);
                ui.allocate_ui_with_layout(most, right, |ui| {
                    ui.add(Label::new(ui::caption(detail)).truncate());
                });
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.add(Label::new(ui::bold(label)).truncate());
                });
            });
        } else {
            ui.add(Label::new(ui::bold(label)).truncate());
            ui.add(Label::new(ui::caption(&entry.detail)).truncate());
        }
    })
}

/// "Start searches with @ # ! * to narrow down results", the symbols as keys.
fn narrow_hint(ui: &mut Ui) {
    let text = t!("switcher.narrow");
    let (before, after) = text.split_once("{keys}").unwrap_or((text, ""));
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = ui::SPACE_XS;
        ui.label(ui::caption(before.trim_end()));
        for (symbol, _) in NARROW {
            ui::key_chip(ui, &symbol.to_string());
        }
        ui.label(ui::caption(after.trim_start()));
    });
}

/// Ctrl+K, or Cmd+K on macOS: opens the switcher, or closes it again. Taken before
/// anything else sees it, so it works while typing a message too. The Settings
/// windows cover the app; it waits until they close.
pub(super) fn shortcut(ctx: &egui::Context, home: &mut Home) {
    if !ctx.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::K)) {
        return;
    }
    if home.switcher.open {
        home.switcher.open = false;
    } else if home.settings.is_none() && home.server_settings.is_none() {
        home.switcher.open();
    }
}

/// The switcher, when open: the search box, then the results by kind. Arrows move,
/// Enter or a click opens, Escape closes.
pub(super) fn show(ctx: &egui::Context, home: &mut Home) {
    if !home.switcher.open {
        return;
    }
    let now = ctx.input(|input| input.time);
    // Taken from the search box first, which would move its cursor or let go of it.
    let (down, up, enter) = ctx.input_mut(|input| {
        let down = input.count_and_consume_key(Modifiers::NONE, Key::ArrowDown);
        let up = input.count_and_consume_key(Modifiers::NONE, Key::ArrowUp);
        (down, up, input.consume_key(Modifiers::NONE, Key::Enter))
    });
    let mut switcher = std::mem::take(&mut home.switcher);
    let mut picked = None;
    let ((), close) = ui::dialog_bare(ctx, "switcher", t!("switcher.title"), WIDTH, |ui| {
        let field = ui.add(
            ui::field(&mut switcher.query)
                .hint_text(t!("switcher.hint"))
                .desired_width(f32::INFINITY),
        );
        field.widget_info(|| {
            egui::WidgetInfo::labeled(Role::SearchInput, true, t!("switcher.title"))
        });
        if std::mem::take(&mut switcher.opening) {
            field.request_focus();
        }
        if field.changed() {
            switcher.selected = 0;
        }
        let groups = switcher.results(home);
        let count: usize = groups.iter().map(|group| group.entries.len()).sum();
        if count > 0 {
            switcher.selected = (switcher.selected + count * up + down - up) % count;
        }
        if enter {
            picked = (groups.iter().flat_map(|group| &group.entries))
                .nth(switcher.selected)
                .map(|entry| entry.target.clone());
        }
        ui.add_space(ui::SPACE_S);
        if count == 0 {
            ui.weak(t!("settings.nothing_found"));
        }
        let moved = down + up > 0;
        let mut at = 0;
        // The results scroll on their own, so the box and the hint stay in view.
        let room = (ctx.content_rect().height() * 0.6).max(4.0 * ROW);
        egui::ScrollArea::vertical()
            .max_height(room)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for group in groups.iter() {
                    ui.add_space(ui::SPACE_XS);
                    ui.horizontal(|ui| {
                        ui.add_space(6.0);
                        ui::caption_label(ui, group.title);
                    });
                    for entry in &group.entries {
                        let selected = at == switcher.selected;
                        if selected {
                            let size = Vec2::new(ui.available_width(), ROW);
                            let rect = Rect::from_min_size(ui.cursor().min, size);
                            ui.painter()
                                .rect_filled(rect, ui::RADIUS_ROW, ui::colors(ui).selected);
                        }
                        let row = result_row(ui, home, entry);
                        if selected && moved {
                            row.scroll_to_me(None);
                        }
                        if row.clicked() {
                            picked = Some(entry.target.clone());
                        }
                        at += 1;
                    }
                }
            });
        ui.add_space(ui::SPACE_S);
        let line = ui.available_rect_before_wrap();
        ui.painter().hline(
            line.x_range(),
            line.top(),
            egui::Stroke::new(1.0, ui::colors(ui).border),
        );
        ui.add_space(ui::SPACE_S);
        narrow_hint(ui);
    });
    if close || picked.is_some() {
        switcher.open = false;
    }
    home.switcher = switcher;
    if let Some(target) = picked {
        let recent = &mut home.switcher.recent;
        recent.retain(|old| *old != target);
        recent.push_front(target.clone());
        recent.truncate(RECENT);
        go(home, &target, now);
        // An option, not a page: its row scrolls into view and lights up.
        if let Target::Setting(_, label) = target {
            ui::show_setting(ctx, label);
        }
    }
}

/// The picture before a result: the person's, or the server's icon for a channel
/// or a server.
fn picture(ui: &mut Ui, home: &Home, entry: &Entry) {
    match &entry.target {
        Target::Person(person) => {
            let none = crate::server::Directory::default();
            let dir = (home.dm_server(person)).map_or(&none, |index| &home.servers[index].dir);
            face(ui, dir, person, &entry.label, PICTURE, false);
        }
        Target::Channel(address, _) | Target::Server(address) => {
            let Some(server) = home.servers.iter().find(|s| s.address == *address) else {
                return;
            };
            match &server.dir.icon {
                Some(icon) => {
                    let (rect, _) =
                        ui.allocate_exact_size(Vec2::splat(PICTURE), egui::Sense::hover());
                    paint_hovered(ui, rect, icon, f32::from(ui::RADIUS));
                }
                None => {
                    // A colour of its own per server, like a person's initials.
                    let seed = address.as_str().bytes().fold(0u8, u8::wrapping_add);
                    avatar(ui, &[seed; 32], server.name(), PICTURE);
                }
            }
        }
        Target::Setting(..) => {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(PICTURE), egui::Sense::hover());
            let c = ui::colors(ui);
            ui.painter().rect_filled(rect, ui::RADIUS, c.side);
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                entry.icon,
                FontId::proportional(ui::TEXT_ICON),
                c.text,
            );
        }
    }
}

/// Open what was picked: the DM (started on a shared server when there is none
/// yet), the channel on its server, the server, or the Settings page.
fn go(home: &mut Home, target: &Target, now: f64) {
    match target {
        // Blocked on another device while the switcher was open.
        Target::Person(person) if home.friends.is_blocked(person) => {}
        Target::Person(person) => home.open_dm(*person, now),
        Target::Channel(address, channel) => {
            let Some(index) = home.index(address) else {
                return;
            };
            if home.servers[index].channel(channel).is_some() {
                home.servers[index].open = Some(*channel);
                home.view = View::Server(index);
                home.layout.list = false;
            }
        }
        Target::Server(address) => {
            if let Some(index) = home.index(address) {
                home.view = View::Server(index);
                // On a phone: its channel list, as tapping the server does.
                home.layout.list = true;
            }
        }
        Target::Setting(tab, _) => home.settings = Some(*tab),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phones_offer_no_desktop_notification_switches() {
        let desktop = t!("settings.desktop_notifications");
        let has = |phone| options(phone).iter().any(|(_, label, _)| *label == desktop);
        assert!(has(false));
        assert!(!has(true));
    }

    #[test]
    fn a_symbol_at_the_start_narrows_the_search() {
        assert_eq!(narrow("@ann"), (Some(Only::People), "ann"));
        assert_eq!(narrow(" #general"), (Some(Only::Text), "general"));
        assert_eq!(narrow("!"), (Some(Only::Voice), ""));
        assert_eq!(narrow("*camp"), (Some(Only::Servers), "camp"));
        assert_eq!(narrow("ann@home"), (None, "ann@home"));
    }

    fn entry(target: Target, label: &str, detail: &str) -> Entry {
        Entry {
            target,
            label: label.into(),
            detail: detail.into(),
            icon: "",
            help: "",
        }
    }

    #[test]
    fn matches_rank_whole_words_before_scattered_letters() {
        assert_eq!(score("", "anything"), Some(0));
        assert_eq!(score("xyz", "general"), None);
        assert_eq!(score("lareneg", "general"), None);
        // Exact, then at the start, then at a word start, then inside a word.
        let exact = score("general", "General").unwrap();
        let start = score("gen", "general").unwrap();
        let word = score("gen", "off general").unwrap();
        let inside = score("ner", "general").unwrap();
        let scattered = score("gnl", "general").unwrap();
        assert!(exact > start && start > word && word > inside && inside > scattered);
        // Spaces typed don't matter; case in other scripts and Japanese still match.
        assert!(score("Voi ce", "voice").is_some());
        assert!(score("ÉT", "été").is_some());
        assert!(score("チャン", "チャンネル").is_some());
        // Letters at word starts beat the same letters scattered inside words.
        assert!(score("vp", "voice processing") > score("vp", "avoid lamp"));
    }

    #[test]
    fn results_group_by_kind_best_kind_first() {
        let person = |n: u8, name: &str| entry(Target::Person([n; 32]), name, "Camp");
        let channel = |n: u8, name: &str| {
            let address: url::Url = "https://camp.example.org/".parse().unwrap();
            entry(Target::Channel(address, [n; 32]), name, "Camp")
        };
        let voice = || {
            let address: url::Url = "https://voice.example.org/".parse().unwrap();
            entry(Target::Server(address), "Voice", "")
        };
        let kinds = || {
            vec![
                (
                    Kind::People,
                    vec![person(1, "Ann"), person(2, "General Lee")],
                ),
                (
                    Kind::Channels,
                    vec![channel(3, "general"), channel(4, "games")],
                ),
                (Kind::Servers, vec![voice()]),
            ]
        };
        let titles = |groups: &[Group]| groups.iter().map(|g| g.title).collect::<Vec<_>>();
        let labels = |group: &Group| {
            (group.entries.iter())
                .map(|e| e.label.clone())
                .collect::<Vec<_>>()
        };

        // An exact channel name puts channels before people.
        let groups = rank(kinds(), "general", &VecDeque::new());
        assert_eq!(
            titles(&groups),
            [Kind::Channels.title(), Kind::People.title()]
        );
        assert_eq!(labels(&groups[0]), ["general"]);
        assert_eq!(labels(&groups[1]), ["General Lee"]);

        // Better matches first within a kind; the detail (the server) counts too.
        let groups = rank(kinds(), "ga", &VecDeque::new());
        assert_eq!(labels(&groups[0]), ["games", "general"]);
        let groups = rank(kinds(), "camp", &VecDeque::new());
        assert_eq!(
            titles(&groups),
            [Kind::People.title(), Kind::Channels.title()]
        );
        assert!(rank(kinds(), "zzz", &VecDeque::new()).is_empty());

        // An empty box: recent picks on top, not again below; the rest in order.
        let recent = VecDeque::from([voice().target, Target::Person([2; 32])]);
        let groups = rank(kinds(), " ", &recent);
        let expected = [
            t!("switcher.recent"),
            Kind::People.title(),
            Kind::Channels.title(),
        ];
        assert_eq!(titles(&groups), expected);
        assert_eq!(labels(&groups[0]), ["Voice", "General Lee"]);
        assert_eq!(labels(&groups[1]), ["Ann"]);
    }
}
