//! This person's name, bio (#201), custom status (#774), local time (#779), banner (#782) and guestbook mode (#786): one default name for every server, which a
//! server can override with a name of its own, and one bio. The default, the bio and
//! which servers have their own name sync to the person's other devices. Each device
//! also keeps the servers it still has to tell about a change made there, like
//! `server::HideOffline`, so a server that was offline catches up when it loads and two
//! devices never write a server back and forth.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::audio::Settings;

/// The longest name, as the name fields allow.
pub const NAME_CHARS: usize = 100;
/// A bio is at most this many characters: two or three sentences, like Discord's
/// 190. Any 190 characters (4 bytes at most each) fit the server's 1024-byte cap.
pub const BIO_CHARS: usize = 190;
pub const BIO_LINES: usize = 8;

/// What servers still have to be told, by server address.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pending {
    pub name: BTreeMap<String, String>,
    pub bio: BTreeMap<String, String>,
    pub status: BTreeMap<String, CustomStatus>,
    /// The offset to publish there, `None` to clear it.
    pub local_time: BTreeMap<String, Option<i16>>,
    /// The banner to store there, `None` for the default from my key.
    pub banner: BTreeMap<String, Option<crate::banner::Banner>>,
    /// Who may write in my guestbook there.
    pub guestbook_mode: BTreeMap<String, rusttalk_core::guestbook::Mode>,
    /// The SHA-256 of the banner picture to store there, `None` to delete it (#813).
    pub banner_picture: BTreeMap<String, Option<[u8; 32]>>,
}

/// What a server shows of my banner picture, for [`Settings::reported_banner_picture`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShownPicture {
    None,
    /// Listed but not decoded yet: wait rather than upload again.
    Loading,
    /// Decoded, with the SHA-256 of the file.
    Picture([u8; 32]),
}

/// A mode a newer device picked reads as unknown here: kept, but never sent, since this
/// app can't name it to a server.
fn sendable(mode: rusttalk_core::guestbook::Mode) -> bool {
    mode != rusttalk_core::guestbook::Mode::Unknown
}

/// A guestbook note as saved (#786): one line, trimmed and cut to `NOTE_CHARS`.
pub fn clean_note(text: &str) -> String {
    let line: String = (text.chars())
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(rusttalk_core::guestbook::NOTE_CHARS)
        .collect();
    line.trim().to_owned()
}

/// Why a note can't be saved, if it can't: it holds a link or invite, as for a status.
pub fn note_problem(text: &str) -> Option<String> {
    rusttalk_core::names::contains_link(text).then(|| t!("guestbook.no_links").into())
}

/// Someone's note as decrypted: unreadable, empty or holding a link is none.
pub fn received_note(clear: &[u8]) -> Option<String> {
    let note = clean_note(std::str::from_utf8(clear).ok()?);
    (!note.is_empty() && note_problem(&note).is_none()).then_some(note)
}

/// `text` cut to the bio's line and character caps, as the editor keeps it.
pub fn fit_bio(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').take(BIO_LINES).collect();
    lines.join("\n").chars().take(BIO_CHARS).collect()
}

/// Why `name` can't be saved, if it can't: it holds a link or invite, which every
/// member would see (#658).
pub fn name_problem(name: &str) -> Option<String> {
    rusttalk_core::names::contains_link(name).then(|| t!("names.no_links").into())
}

/// Someone else's name as decrypted: one holding a link is dropped, so they show as
/// "Member ####", and an overlong one is cut to what the name fields allow.
pub fn received_name(name: Option<String>) -> Option<String> {
    let name = name.filter(|name| !rusttalk_core::names::contains_link(name))?;
    Some(match name.char_indices().nth(NAME_CHARS) {
        Some((end, _)) => format!("{}…", &name[..end]),
        None => name,
    })
}

/// The bio as it is saved.
pub fn clean_bio(text: &str) -> String {
    fit_bio(text.trim()).trim_end().to_owned()
}

/// Why `text` can't be a status, if it can't: like names, everyone sees it, so no links.
pub fn status_problem(text: &str) -> Option<String> {
    rusttalk_core::names::contains_link(text).then(|| t!("custom_status.no_links").into())
}

/// A custom status is at most this many characters, emoji included.
pub const STATUS_CHARS: usize = 80;

/// A custom status (#774): one line and, optionally, when it clears (unix seconds).
/// Sealed as `Metadata::Status`. An empty text is no status; it syncs as such, so
/// clearing on one device clears on the others too.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomStatus {
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<i64>,
}

impl CustomStatus {
    /// `text` as saved: its first line, trimmed and cut to [`STATUS_CHARS`].
    pub fn new(text: &str, until: Option<i64>) -> Self {
        let line = text.lines().next().unwrap_or_default().trim();
        let text = line.chars().take(STATUS_CHARS).collect::<String>();
        let text = text.trim_end().to_owned();
        let until = until.filter(|_| !text.is_empty());
        Self { text, until }
    }

    /// The status to show at `now` (unix seconds): none once empty or cleared.
    pub fn live(&self, now: i64) -> Option<&Self> {
        (!self.text.is_empty() && self.until.is_none_or(|until| until > now)).then_some(self)
    }

    /// What is sealed and sent; `None` clears it on the server.
    pub fn sealed_text(&self) -> Option<Vec<u8>> {
        (!self.text.is_empty()).then(|| serde_json::to_vec(self).unwrap_or_default())
    }

    /// Someone's status as decrypted: read like typed input, so nobody can send a
    /// long or multi-line one. Unreadable is no status.
    pub fn received(clear: &[u8]) -> Option<Self> {
        let status: Self = serde_json::from_slice(clear).ok()?;
        let status = Self::new(&status.text, status.until);
        (!status.text.is_empty() && status_problem(&status.text).is_none()).then_some(status)
    }
}

/// Offsets in use on Earth, in minutes from UTC: −12:00 to +14:00.
pub const OFFSETS: std::ops::RangeInclusive<i16> = -720..=840;

/// Whether `minutes` is a real UTC offset: in [`OFFSETS`] and on a 15-minute step.
pub fn valid_offset(minutes: i16) -> bool {
    OFFSETS.contains(&minutes) && minutes % 15 == 0
}

/// This device's current UTC offset in minutes, daylight saving time included.
pub fn device_offset() -> i16 {
    let seconds = chrono::Local::now().offset().local_minus_utc();
    i16::try_from(seconds / 60).unwrap_or_default()
}

/// Showing my local time on my profile (#779). Off by default. Only the offset in
/// minutes leaves the device, sealed as `Metadata::LocalTime`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalTime {
    pub shown: bool,
    /// A fixed offset in minutes; `None` follows this device.
    pub fixed: Option<i16>,
    /// The offset last published while following a device. Only the device that
    /// published it writes it, so every device queues the same value (#810).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub followed: Option<i16>,
}

impl LocalTime {
    /// The offset others should see while this device is at `device`, if shown.
    pub fn published(self, device: i16) -> Option<i16> {
        let offset = self
            .fixed
            .filter(|fixed| valid_offset(*fixed))
            .unwrap_or(device);
        (self.shown && valid_offset(offset)).then_some(offset)
    }

    /// What servers should show now: the offset whichever device published last, or
    /// `device` while none did.
    pub fn current(self, device: i16) -> Option<i16> {
        let followed = self.followed.filter(|offset| valid_offset(*offset));
        self.published(followed.unwrap_or(device))
    }

    /// Whether a device now at `device`, which last published at `last`, should publish
    /// again: only when following the device and its own offset changed.
    pub fn moved(self, last: Option<i16>, device: i16) -> bool {
        self.shown && self.fixed.is_none() && last.is_some_and(|last| last != device)
    }
}

#[derive(Serialize, Deserialize)]
struct Offset {
    offset: i16,
}

/// What is sealed and sent for `offset`.
pub fn sealed_offset(offset: i16) -> Vec<u8> {
    serde_json::to_vec(&Offset { offset }).unwrap_or_default()
}

/// Someone's offset as decrypted; anything but a real offset is none.
pub fn received_offset(clear: &[u8]) -> Option<i16> {
    let Offset { offset } = serde_json::from_slice(clear).ok()?;
    valid_offset(offset).then_some(offset)
}

impl Settings {
    /// Whether this person picked a name of its own on `server`.
    pub fn own_name(&self, server: &Url) -> bool {
        self.name_overrides.iter().any(|s| s == server.as_str())
    }

    fn set_own_name(&mut self, server: &Url, own: bool) {
        self.name_overrides.retain(|s| s != server.as_str());
        if own {
            self.name_overrides.push(server.to_string());
            self.name_overrides.sort();
        }
    }

    /// The person changed their default name here: every server without its own
    /// name gets it. Returns those servers.
    pub fn set_default_name<'a>(
        &mut self,
        name: &str,
        servers: impl Iterator<Item = &'a Url>,
    ) -> Vec<Url> {
        self.display_name = name.to_owned();
        let follow: Vec<Url> = servers.filter(|s| !self.own_name(s)).cloned().collect();
        for server in &follow {
            (self.profile_pending.name).insert(server.to_string(), name.to_owned());
        }
        follow
    }

    /// The person changed their bio here: every server gets it.
    pub fn set_bio<'a>(&mut self, bio: &str, servers: impl Iterator<Item = &'a Url>) {
        self.bio = bio.to_owned();
        for server in servers {
            (self.profile_pending.bio).insert(server.to_string(), bio.to_owned());
        }
    }

    /// The person set or cleared their custom status here: every server gets it.
    pub fn set_custom_status<'a>(
        &mut self,
        status: CustomStatus,
        servers: impl Iterator<Item = &'a Url>,
    ) {
        for server in servers {
            (self.profile_pending.status).insert(server.to_string(), status.clone());
        }
        self.custom_status = status;
    }

    /// The person changed whether and how their local time shows: every server gets
    /// what it publishes with this device at `device` minutes from UTC.
    pub fn set_local_time<'a>(
        &mut self,
        local_time: LocalTime,
        device: i16,
        servers: impl Iterator<Item = &'a Url>,
    ) -> Option<i16> {
        self.local_time = local_time;
        if local_time.shown && local_time.fixed.is_none() {
            self.local_time.followed = Some(device);
        }
        let offset = local_time.published(device);
        for server in servers {
            (self.profile_pending.local_time).insert(server.to_string(), offset);
        }
        offset
    }

    /// The person chose a banner or went back to the default: every server gets it.
    pub fn set_banner<'a>(
        &mut self,
        mine: crate::banner::Mine,
        servers: impl Iterator<Item = &'a Url>,
    ) -> Option<crate::banner::Banner> {
        // The picture has a call of its own; the editor only passes it along.
        let mine = crate::banner::Mine {
            picture: self.banner.picture,
            ..mine
        };
        self.banner = mine;
        for server in servers {
            (self.profile_pending.banner).insert(server.to_string(), mine.published());
        }
        mine.published()
    }

    /// The person uploaded a banner picture with this SHA-256, or removed it: every
    /// server gets it.
    pub fn set_banner_picture<'a>(
        &mut self,
        picture: Option<[u8; 32]>,
        servers: impl Iterator<Item = &'a Url>,
    ) {
        self.banner.picture = picture;
        for server in servers {
            (self.profile_pending.banner_picture).insert(server.to_string(), picture);
        }
    }

    /// The person picked who may write in their guestbook: every server gets it.
    pub fn set_guestbook_mode<'a>(
        &mut self,
        mode: rusttalk_core::guestbook::Mode,
        servers: impl Iterator<Item = &'a Url>,
    ) {
        self.guestbook_mode = mode;
        if mode == rusttalk_core::guestbook::Mode::Unknown {
            return;
        }
        for server in servers {
            (self.profile_pending.guestbook_mode).insert(server.to_string(), mode);
        }
    }

    /// The person saved `name` for `server` only. Their default name there counts as
    /// no name of its own, so it follows later changes.
    pub fn name_on(&mut self, server: &Url, name: &str) {
        if self.display_name.is_empty() {
            self.display_name = name.to_owned();
        }
        let own = name != self.display_name;
        self.set_own_name(server, own);
        self.profile_pending.name.remove(server.as_str());
    }

    /// "Use my default name" on `server`: returns the name to send it.
    pub fn use_default_name(&mut self, server: &Url) -> Option<String> {
        self.set_own_name(server, false);
        let name = self.display_name.clone();
        (!name.is_empty()).then(|| {
            (self.profile_pending.name).insert(server.to_string(), name.clone());
            name
        })
    }

    /// Joined `server` with `name` (the join page fills in the default). The first
    /// name becomes the default; another one is that server's own. The server starts
    /// without a bio, so it is told this one.
    pub fn joined(&mut self, server: &Url, name: &str) {
        if name.is_empty() {
            self.use_default_name(server);
        } else {
            self.name_on(server, name);
        }
        if !self.bio.is_empty() {
            (self.profile_pending.bio).insert(server.to_string(), self.bio.clone());
        }
        if !self.custom_status.text.is_empty() {
            (self.profile_pending.status).insert(server.to_string(), self.custom_status.clone());
        }
        if let Some(offset) = self.local_time.current(device_offset()) {
            (self.profile_pending.local_time).insert(server.to_string(), Some(offset));
        }
        if let Some(banner) = self.banner.published().filter(|_| self.banner.sendable()) {
            (self.profile_pending.banner).insert(server.to_string(), Some(banner));
        }
        if let Some(picture) = self.banner.picture {
            (self.profile_pending.banner_picture).insert(server.to_string(), Some(picture));
        }
        if sendable(self.guestbook_mode) && self.guestbook_mode != Default::default() {
            (self.profile_pending.guestbook_mode).insert(server.to_string(), self.guestbook_mode);
        }
    }

    /// A server this person is no longer in has nothing left to be told.
    pub fn left(&mut self, server: &Url) {
        self.profile_pending.name.remove(server.as_str());
        self.profile_pending.bio.remove(server.as_str());
        self.profile_pending.status.remove(server.as_str());
        self.profile_pending.local_time.remove(server.as_str());
        self.profile_pending.banner.remove(server.as_str());
        self.profile_pending.guestbook_mode.remove(server.as_str());
        self.profile_pending.banner_picture.remove(server.as_str());
    }

    /// After taking over synced values from another device: what this device still
    /// had to send is the newest default and bio now, so both devices send the same.
    pub fn adopt_pending(&mut self) {
        let overrides = self.name_overrides.clone();
        let pending = &mut self.profile_pending;
        pending.name.retain(|server, _| !overrides.contains(server));
        for name in pending.name.values_mut() {
            name.clone_from(&self.display_name);
        }
        for bio in pending.bio.values_mut() {
            bio.clone_from(&self.bio);
        }
        for status in pending.status.values_mut() {
            status.clone_from(&self.custom_status);
        }
        let offset = self.local_time.current(device_offset());
        for value in pending.local_time.values_mut() {
            *value = offset;
        }
        if self.banner.sendable() {
            for value in pending.banner.values_mut() {
                *value = self.banner.published();
            }
        } else {
            pending.banner.clear();
        }
        for value in pending.banner_picture.values_mut() {
            *value = self.banner.picture;
        }
        if sendable(self.guestbook_mode) {
            for value in pending.guestbook_mode.values_mut() {
                *value = self.guestbook_mode;
            }
        } else {
            pending.guestbook_mode.clear();
        }
    }

    /// A server reported this person's name and bio there; returns what to send it.
    /// Without anything pending for that server, nothing is sent, so a change made
    /// on another device is never written back; only a server without a name at all
    /// gets the default. `bios` is false on servers that don't store bios.
    pub fn reported(
        &mut self,
        server: &Url,
        name: Option<&str>,
        bio: Option<&str>,
        bios: bool,
    ) -> (Option<String>, Option<String>) {
        let key = server.as_str();
        let unnamed = name.is_none() && !self.display_name.is_empty() && !self.own_name(server);
        let pending = &mut self.profile_pending;
        let send_name = match pending.name.get(key) {
            Some(want) if Some(want.as_str()) == name => {
                pending.name.remove(key);
                None
            }
            Some(want) => Some(want.clone()),
            None if unnamed => Some(self.display_name.clone()),
            None => None,
        };
        let pending = &mut self.profile_pending;
        let send_bio = match pending.bio.get(key) {
            Some(want) if bios && want.as_str() != bio.unwrap_or_default() => Some(want.clone()),
            Some(_) => {
                pending.bio.remove(key);
                None
            }
            None => None,
        };
        (send_name, send_bio)
    }

    /// Like [`Self::reported`] for the custom status: what to send `server`, which shows
    /// `theirs`. `statuses` is false on servers that don't store them.
    pub fn reported_status(
        &mut self,
        server: &Url,
        theirs: Option<&CustomStatus>,
        statuses: bool,
    ) -> Option<CustomStatus> {
        let key = server.as_str();
        let theirs = theirs.cloned().unwrap_or_default();
        match self.profile_pending.status.get(key) {
            Some(want) if statuses && *want != theirs => Some(want.clone()),
            Some(_) => {
                self.profile_pending.status.remove(key);
                None
            }
            None => None,
        }
    }

    /// Like [`Self::reported_status`] for the local time offset `theirs` on `server`.
    pub fn reported_local_time(
        &mut self,
        server: &Url,
        theirs: Option<i16>,
        stored: bool,
    ) -> Option<Option<i16>> {
        let key = server.as_str();
        match self.profile_pending.local_time.get(key) {
            Some(want) if stored && *want != theirs => Some(*want),
            Some(_) => {
                self.profile_pending.local_time.remove(key);
                None
            }
            None => None,
        }
    }

    /// Like [`Self::reported_status`] for my banner picture as `server` shows it: the
    /// SHA-256 to upload, `None` to delete it, or nothing to do. `stored` is false on
    /// servers that don't store banner pictures.
    pub fn reported_banner_picture(
        &mut self,
        server: &Url,
        shown: ShownPicture,
        stored: bool,
    ) -> Option<Option<[u8; 32]>> {
        let key = server.as_str();
        let want = *self.profile_pending.banner_picture.get(key)?;
        let done = match (want, shown) {
            (None, ShownPicture::None) => true,
            (Some(want), ShownPicture::Picture(theirs)) => want == theirs,
            _ => false,
        };
        if done || !stored {
            self.profile_pending.banner_picture.remove(key);
            return None;
        }
        match (want, shown) {
            (Some(_), ShownPicture::Loading) => None,
            _ => Some(want),
        }
    }

    /// Like [`Self::reported_status`] for the banner `theirs` on `server`.
    pub fn reported_banner(
        &mut self,
        server: &Url,
        theirs: Option<crate::banner::Banner>,
        stored: bool,
    ) -> Option<Option<crate::banner::Banner>> {
        let key = server.as_str();
        match self.profile_pending.banner.get(key) {
            Some(want) if stored && *want != theirs => Some(*want),
            Some(_) => {
                self.profile_pending.banner.remove(key);
                None
            }
            None => None,
        }
    }

    /// Like [`Self::reported_status`] for the guestbook mode `theirs` on `server`;
    /// `None` on servers without guestbooks.
    pub fn reported_guestbook_mode(
        &mut self,
        server: &Url,
        theirs: Option<rusttalk_core::guestbook::Mode>,
    ) -> Option<rusttalk_core::guestbook::Mode> {
        let key = server.as_str();
        match self.profile_pending.guestbook_mode.get(key) {
            Some(want) if sendable(*want) && theirs.is_some_and(|theirs| theirs != *want) => {
                Some(*want)
            }
            Some(_) => {
                self.profile_pending.guestbook_mode.remove(key);
                None
            }
            None => None,
        }
    }

    /// Once, for people from before default names: the name used on most servers
    /// becomes the default and servers with another name keep it as their own.
    /// `names` has each server's name, or `None` for a server not loaded yet, which
    /// keeps its name too. Returns whether there was anything to migrate.
    pub fn migrate(&mut self, names: &[(&Url, Option<Option<&str>>)]) -> bool {
        if !self.display_name.is_empty() {
            return false;
        }
        let mut counts: Vec<(&str, usize)> = Vec::new();
        for name in names.iter().filter_map(|(_, name)| name.flatten()) {
            match counts.iter_mut().find(|(seen, _)| *seen == name) {
                Some((_, count)) => *count += 1,
                None => counts.push((name, 1)),
            }
        }
        // The first one listed wins a tie.
        let Some(most) = counts.iter().rev().max_by_key(|(_, count)| *count) else {
            return false;
        };
        self.display_name = most.0.to_owned();
        for (server, name) in names {
            match name {
                Some(None) => {
                    self.use_default_name(server);
                }
                Some(Some(name)) if *name == self.display_name => self.set_own_name(server, false),
                _ => self.set_own_name(server, true),
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(n: u8) -> Url {
        format!("https://server{n}.test/").parse().unwrap()
    }

    #[test]
    fn received_names_drop_links_and_stay_short() {
        assert_eq!(received_name(Some("Ann".into())).as_deref(), Some("Ann"));
        assert_eq!(received_name(Some("rusttalk://a.test/i/x#y".into())), None);
        assert_eq!(received_name(Some("go www.a.test".into())), None);
        assert_eq!(received_name(None), None);
        let long = received_name(Some("é".repeat(NAME_CHARS + 5))).unwrap();
        assert_eq!(long, format!("{}…", "é".repeat(NAME_CHARS)));
        assert!(name_problem("J. Smith").is_none());
        assert!(name_problem("https://a.test").is_some());
    }

    #[test]
    fn a_new_default_reaches_servers_without_their_own_name() {
        let (a, b, c) = (server(1), server(2), server(3));
        let mut me = Settings::default();
        me.joined(&a, "Ann");
        me.joined(&b, "Annie");
        me.joined(&c, "Ann");
        assert_eq!(me.display_name, "Ann");
        assert!(me.own_name(&b) && !me.own_name(&a));
        let told = me.set_default_name("Anna", [&a, &b, &c].into_iter());
        assert_eq!(told, [a.clone(), c.clone()]);
        // A took it; C was offline and still gets it when it loads, B keeps its name.
        assert_eq!(me.reported(&a, Some("Anna"), None, true), (None, None));
        assert_eq!(me.reported(&b, Some("Annie"), None, true), (None, None));
        let restarted: Settings =
            serde_json::from_value(serde_json::to_value(&me).unwrap()).unwrap();
        let mut me = restarted;
        assert_eq!(
            me.reported(&c, Some("Ann"), None, true).0.as_deref(),
            Some("Anna")
        );
        assert_eq!(me.reported(&c, Some("Anna"), None, true).0, None);
        assert!(me.profile_pending.name.is_empty());
    }

    #[test]
    fn clearing_an_override_sends_the_default_and_follows_it_again() {
        let (a, b) = (server(1), server(2));
        let mut me = Settings::default();
        me.joined(&a, "Ann");
        me.joined(&b, "Boss");
        assert_eq!(me.use_default_name(&b).as_deref(), Some("Ann"));
        assert!(!me.own_name(&b));
        assert_eq!(
            me.reported(&b, Some("Boss"), None, true).0.as_deref(),
            Some("Ann")
        );
        assert_eq!(me.reported(&b, Some("Ann"), None, true).0, None);
        assert_eq!(me.set_default_name("Anna", [&a, &b].into_iter()).len(), 2);
        // Saving the default as a server's own name keeps it following.
        me.name_on(&a, "Anna");
        assert!(!me.own_name(&a));
    }

    #[test]
    fn a_change_from_another_device_is_not_written_back() {
        let a = server(1);
        let mut first = Settings::default();
        first.joined(&a, "Ann");
        first.profile_pending = Pending::default();
        let mut second = first.clone();
        first.set_default_name("Anna", [&a].into_iter());
        // The second device hasn't synced yet: the server's new name is left alone.
        assert_eq!(second.reported(&a, Some("Anna"), None, true), (None, None));
        // Both had a change pending: once synced, both send the newest one.
        second.set_default_name("Annie", [&a].into_iter());
        second.display_name = "Anna".into();
        second.adopt_pending();
        assert_eq!(second.profile_pending.name[a.as_str()], "Anna");
        // A server without any name gets the default.
        assert_eq!(
            second.reported(&a, None, None, true).0.as_deref(),
            Some("Anna")
        );
    }

    #[test]
    fn bios_reach_every_server_that_stores_them() {
        let (a, b, old) = (server(1), server(2), server(3));
        let mut me = Settings::default();
        me.set_bio("Hi :wave:", [&a, &b, &old].into_iter());
        assert_eq!(
            me.reported(&a, None, None, true).1.as_deref(),
            Some("Hi :wave:")
        );
        assert_eq!(me.reported(&a, Some("x"), Some("Hi :wave:"), true).1, None);
        // An older server drops bios: nothing to wait for there.
        assert_eq!(me.reported(&old, None, None, false).1, None);
        me.set_bio("", [&a].into_iter());
        assert_eq!(
            me.reported(&a, None, Some("Hi :wave:"), true).1.as_deref(),
            Some("")
        );
        assert_eq!(me.reported(&a, None, None, true).1, None);
        me.left(&b);
        assert!(me.profile_pending.bio.is_empty());
        // A new server is told the bio.
        me.set_bio("Hello", std::iter::empty());
        me.joined(&b, "Ann");
        assert_eq!(me.profile_pending.bio[b.as_str()], "Hello");
    }

    #[test]
    fn a_custom_status_is_one_short_line_until_its_time() {
        let status = CustomStatus::new("  Lunch 🍜\nsecond line", Some(100));
        assert_eq!(status.text, "Lunch 🍜");
        assert!(status.live(99).is_some() && status.live(100).is_none());
        assert!(CustomStatus::new("Away", None).live(i64::MAX).is_some());
        let long = CustomStatus::new(&"é".repeat(STATUS_CHARS + 5), None);
        assert_eq!(long.text.chars().count(), STATUS_CHARS);
        // Empty is no status, and has no end time.
        let empty = CustomStatus::new("  ", Some(5));
        assert_eq!(empty, CustomStatus::default());
        assert!(empty.live(0).is_none() && empty.sealed_text().is_none());
        // What others send is read like typed text.
        let sent = status.sealed_text().unwrap();
        assert_eq!(CustomStatus::received(&sent), Some(status));
        let hostile =
            serde_json::to_vec(&serde_json::json!({"text": "a\nb".repeat(500), "until": 7}));
        let hostile = CustomStatus::received(&hostile.unwrap()).unwrap();
        assert_eq!((hostile.text.as_str(), hostile.until), ("a", Some(7)));
        assert_eq!(CustomStatus::received(b"not json"), None);
        assert_eq!(CustomStatus::received(br#"{"text":""}"#), None);
        let link = CustomStatus::new("join rusttalk://a.test/i/x", None).sealed_text();
        assert_eq!(CustomStatus::received(&link.unwrap()), None);
    }

    #[test]
    fn custom_statuses_reach_every_server_that_stores_them() {
        let (a, b, old) = (server(1), server(2), server(3));
        let mut me = Settings::default();
        let lunch = CustomStatus::new("Lunch", Some(100));
        me.set_custom_status(lunch.clone(), [&a, &b, &old].into_iter());
        assert_eq!(me.reported_status(&a, None, true), Some(lunch.clone()));
        assert_eq!(me.reported_status(&a, Some(&lunch), true), None);
        assert_eq!(me.reported_status(&old, None, false), None);
        // Clearing sends an empty one until the server shows none.
        me.set_custom_status(CustomStatus::default(), [&a].into_iter());
        assert_eq!(
            me.reported_status(&a, Some(&lunch), true),
            Some(CustomStatus::default())
        );
        assert_eq!(me.reported_status(&a, None, true), None);
        me.left(&b);
        assert!(me.profile_pending.status.is_empty());
        // A new server is told a set status.
        me.set_custom_status(lunch.clone(), std::iter::empty());
        me.joined(&b, "Ann");
        assert_eq!(me.profile_pending.status[b.as_str()], lunch);
        // A clear on another device syncs here too, and is what is still to send.
        let mut other = me.clone();
        other.set_custom_status(CustomStatus::default(), std::iter::empty());
        let synced = crate::device_sync::synced(&other);
        let mut adopted = crate::device_sync::adopt(&me, &synced);
        adopted.adopt_pending();
        assert_eq!(adopted.custom_status, CustomStatus::default());
        assert_eq!(
            adopted.profile_pending.status[b.as_str()],
            CustomStatus::default()
        );
    }

    #[test]
    fn only_real_offsets_are_shown_and_received() {
        assert!(valid_offset(0) && valid_offset(330) && valid_offset(-720) && valid_offset(840));
        assert!(!valid_offset(7) && !valid_offset(-735) && !valid_offset(855));
        assert_eq!(received_offset(&sealed_offset(540)), Some(540));
        assert_eq!(received_offset(br#"{"offset":10000}"#), None);
        assert_eq!(received_offset(br#"{"offset":61}"#), None);
        assert_eq!(received_offset(b"9"), None);
        // Off by default; on, it follows the device unless fixed.
        let mut local = LocalTime::default();
        assert_eq!(local.published(60), None);
        local.shown = true;
        assert_eq!(local.published(60), Some(60));
        local.fixed = Some(-300);
        assert_eq!(local.published(60), Some(-300));
        local.fixed = Some(13);
        assert_eq!(local.published(60), Some(60));
    }

    #[test]
    fn local_time_reaches_every_server_and_turning_it_off_syncs() {
        let (a, b, old) = (server(1), server(2), server(3));
        let mut me = Settings::default();
        let on = LocalTime {
            shown: true,
            ..LocalTime::default()
        };
        assert_eq!(
            me.set_local_time(on, 60, [&a, &b, &old].into_iter()),
            Some(60)
        );
        assert_eq!(me.reported_local_time(&a, None, true), Some(Some(60)));
        assert_eq!(me.reported_local_time(&a, Some(60), true), None);
        assert_eq!(me.reported_local_time(&old, None, false), None);
        // Off clears it until the server shows none.
        me.set_local_time(LocalTime::default(), 60, [&a].into_iter());
        assert_eq!(me.reported_local_time(&a, Some(60), true), Some(None));
        assert_eq!(me.reported_local_time(&a, None, true), None);
        me.left(&b);
        assert!(me.profile_pending.local_time.is_empty());
        // Turned off on another device: off here too, and that is what is still to send.
        me.set_local_time(on, 60, [&b].into_iter());
        let mut other = me.clone();
        other.local_time = LocalTime::default();
        let synced = crate::device_sync::synced(&other);
        let mut adopted = crate::device_sync::adopt(&me, &synced);
        adopted.adopt_pending();
        assert!(!adopted.local_time.shown);
        assert_eq!(adopted.profile_pending.local_time[b.as_str()], None);
    }

    #[test]
    fn only_this_devices_own_move_publishes_its_local_time() {
        let auto = LocalTime {
            shown: true,
            ..LocalTime::default()
        };
        // Berlin turned it on, then the clocks went forward: publish.
        assert!(auto.moved(Some(60), 120));
        assert!(!auto.moved(Some(60), 60));
        // A device that never published here (on elsewhere, synced) stays quiet.
        assert!(!auto.moved(None, 60));
        let fixed = LocalTime {
            fixed: Some(540),
            ..auto
        };
        assert!(!fixed.moved(Some(60), 120));
        assert!(!LocalTime::default().moved(Some(60), 120));
        // The device's last offset never syncs.
        let me = Settings {
            local_time_device: Some(60),
            ..Settings::default()
        };
        let synced = crate::device_sync::synced(&me);
        let adopted = crate::device_sync::adopt(&Settings::default(), &synced);
        assert_eq!(adopted.local_time_device, None);
    }

    #[test]
    fn banner_pictures_reach_every_server_and_wait_for_what_they_show() {
        use ShownPicture::{Loading, None as Nothing, Picture};
        let (a, b, old) = (server(1), server(2), server(3));
        let (mine, other) = ([7; 32], [8; 32]);
        let mut me = Settings::default();
        me.set_banner_picture(Some(mine), [&a, &b, &old].into_iter());
        assert_eq!(
            me.reported_banner_picture(&a, Nothing, true),
            Some(Some(mine))
        );
        assert_eq!(
            me.reported_banner_picture(&a, Picture(other), true),
            Some(Some(mine))
        );
        // Uploaded, but not decoded here yet: wait instead of uploading again.
        assert_eq!(me.reported_banner_picture(&a, Loading, true), None);
        assert_eq!(me.reported_banner_picture(&a, Picture(mine), true), None);
        assert!(!me.profile_pending.banner_picture.contains_key(a.as_str()));
        // A server without banner pictures is skipped.
        assert_eq!(me.reported_banner_picture(&old, Nothing, false), None);
        assert!(!me.profile_pending.banner_picture.contains_key(old.as_str()));
        // Removing it deletes it until the server shows none.
        me.set_banner_picture(None, [&a].into_iter());
        assert_eq!(me.reported_banner_picture(&a, Loading, true), Some(None));
        assert_eq!(me.reported_banner_picture(&a, Nothing, true), None);
        // A new server is told; choosing a banner style keeps the picture.
        me.set_banner_picture(Some(mine), std::iter::empty());
        me.joined(&server(4), "Ann");
        assert_eq!(
            me.profile_pending.banner_picture[server(4).as_str()],
            Some(mine)
        );
        me.set_banner(crate::banner::Mine::default(), std::iter::empty());
        assert_eq!(me.banner.picture, Some(mine));
        me.left(&server(4));
        assert!(
            !me.profile_pending
                .banner_picture
                .contains_key(server(4).as_str())
        );
        // Removed on another device: what is still to send here is the removal.
        let mut there = me.clone();
        there.banner.picture = None;
        let synced = crate::device_sync::synced(&there);
        let mut adopted = crate::device_sync::adopt(&me, &synced);
        adopted.adopt_pending();
        assert_eq!(adopted.banner.picture, None);
        assert_eq!(adopted.profile_pending.banner_picture[b.as_str()], None);
        // Settings from before pictures still read.
        let old: crate::banner::Mine = serde_json::from_str(r#"{"chosen":true}"#).unwrap();
        assert_eq!(old.picture, None);
    }

    #[test]
    fn queued_local_time_is_the_last_published_offset_on_every_device() {
        let (a, b) = (server(1), server(2));
        let auto = LocalTime {
            shown: true,
            ..LocalTime::default()
        };
        // The desktop in Berlin queued +60 for a server that is down.
        let mut desktop = Settings::default();
        desktop.set_local_time(auto, 60, [&a].into_iter());
        // The phone in Tokyo publishes +540 while it is still down.
        let mut phone =
            crate::device_sync::adopt(&Settings::default(), &crate::device_sync::synced(&desktop));
        phone.set_local_time(auto, 540, [&a].into_iter());
        assert_eq!(phone.local_time.followed, Some(540));
        // The desktop takes the sync: both now queue +540, so they stop overwriting each other.
        let mut desktop = crate::device_sync::adopt(&desktop, &crate::device_sync::synced(&phone));
        desktop.adopt_pending();
        assert_eq!(desktop.profile_pending.local_time[a.as_str()], Some(540));
        // And the phone, synced back, keeps its own value.
        let mut phone = crate::device_sync::adopt(&phone, &crate::device_sync::synced(&desktop));
        phone.adopt_pending();
        assert_eq!(phone.profile_pending.local_time[a.as_str()], Some(540));
        // A server joined from the desktop gets the phone's offset too.
        desktop.joined(&b, "Ann");
        assert_eq!(desktop.profile_pending.local_time[b.as_str()], Some(540));
        // A fixed offset wins, and a bad synced value falls back to this device.
        desktop.local_time.fixed = Some(-300);
        assert_eq!(desktop.local_time.current(60), Some(-300));
        desktop.local_time.fixed = None;
        desktop.local_time.followed = Some(13);
        assert_eq!(desktop.local_time.current(60), Some(60));
        // Settings from before this field still read, following this device.
        let old: LocalTime = serde_json::from_str(r#"{"shown":true,"fixed":null}"#).unwrap();
        assert_eq!(old.current(60), Some(60));
    }

    #[test]
    fn banners_reach_every_server_and_the_default_syncs() {
        use crate::banner::{Banner, Mine, Style};
        let (a, b, old) = (server(1), server(2), server(3));
        let mut me = Settings::default();
        let stars = Banner {
            style: Style::Stars,
            ..Banner::default()
        };
        let chosen = Mine {
            picture: None,
            chosen: true,
            banner: stars,
        };
        assert_eq!(
            me.set_banner(chosen, [&a, &b, &old].into_iter()),
            Some(stars)
        );
        assert_eq!(me.reported_banner(&a, None, true), Some(Some(stars)));
        assert_eq!(me.reported_banner(&a, Some(stars), true), None);
        assert_eq!(me.reported_banner(&old, None, false), None);
        // Back to the default clears it until the server shows none.
        me.set_banner(Mine::default(), [&a].into_iter());
        assert_eq!(me.reported_banner(&a, Some(stars), true), Some(None));
        assert_eq!(me.reported_banner(&a, None, true), None);
        me.left(&b);
        assert!(me.profile_pending.banner.is_empty());
        // A new server is told a chosen banner.
        me.set_banner(chosen, std::iter::empty());
        me.joined(&b, "Ann");
        assert_eq!(me.profile_pending.banner[b.as_str()], Some(stars));
        // The default picked on another device syncs here too.
        let mut other = me.clone();
        other.banner = Mine::default();
        let synced = crate::device_sync::synced(&other);
        let mut adopted = crate::device_sync::adopt(&me, &synced);
        adopted.adopt_pending();
        assert!(!adopted.banner.chosen);
        assert_eq!(adopted.profile_pending.banner[b.as_str()], None);
        // A style from a newer device: the rest of the settings still sync, and
        // nothing is sent, so the newer device's choice stands (#811).
        let mut other = me.clone();
        other.bio = "Hi".into();
        let mut synced = crate::device_sync::synced(&other);
        synced.insert(
            "banner".into(),
            serde_json::json!({"chosen": true, "banner": {"style": "spirals"}}),
        );
        let mut adopted = crate::device_sync::adopt(&me, &synced);
        assert_eq!(adopted.bio, "Hi");
        assert_eq!(adopted.banner.banner.style, Style::Unknown);
        adopted.adopt_pending();
        assert!(adopted.profile_pending.banner.is_empty());
        adopted.joined(&server(4), "Ann");
        assert!(adopted.profile_pending.banner.is_empty());
    }

    #[test]
    fn guestbook_modes_reach_every_server_and_sync() {
        use rusttalk_core::guestbook::Mode;
        let (a, b, old) = (server(1), server(2), server(3));
        let mut me = Settings::default();
        me.set_guestbook_mode(Mode::Off, [&a, &b, &old].into_iter());
        assert_eq!(
            me.reported_guestbook_mode(&a, Some(Mode::Approve)),
            Some(Mode::Off)
        );
        assert_eq!(me.reported_guestbook_mode(&a, Some(Mode::Off)), None);
        // A server without guestbooks has nothing to be told.
        assert_eq!(me.reported_guestbook_mode(&old, None), None);
        assert!(!me.profile_pending.guestbook_mode.contains_key(old.as_str()));
        me.left(&b);
        assert!(me.profile_pending.guestbook_mode.is_empty());
        // A new server starts with approval, so only another mode is sent.
        me.joined(&b, "Ann");
        assert_eq!(me.profile_pending.guestbook_mode[b.as_str()], Mode::Off);
        let mut other = me.clone();
        other.guestbook_mode = Mode::Open;
        let synced = crate::device_sync::synced(&other);
        let mut adopted = crate::device_sync::adopt(&me, &synced);
        adopted.adopt_pending();
        assert_eq!(adopted.guestbook_mode, Mode::Open);
        assert_eq!(
            adopted.profile_pending.guestbook_mode[b.as_str()],
            Mode::Open
        );
    }

    #[test]
    fn a_mode_from_a_newer_device_is_never_sent() {
        use rusttalk_core::guestbook::Mode;
        let (a, b) = (server(1), server(2));
        let mut me = Settings::default();
        me.set_guestbook_mode(Mode::Off, [&a].into_iter());
        let mut other = me.clone();
        other.guestbook_mode = Mode::Unknown;
        let synced = crate::device_sync::synced(&other);
        let mut adopted = crate::device_sync::adopt(&me, &synced);
        adopted.adopt_pending();
        assert_eq!(adopted.guestbook_mode, Mode::Unknown);
        assert!(adopted.profile_pending.guestbook_mode.is_empty());
        adopted.set_guestbook_mode(Mode::Unknown, [&a].into_iter());
        adopted.joined(&b, "Ann");
        assert!(adopted.profile_pending.guestbook_mode.is_empty());
        adopted
            .profile_pending
            .guestbook_mode
            .insert(a.to_string(), Mode::Unknown);
        assert_eq!(adopted.reported_guestbook_mode(&a, Some(Mode::Off)), None);
        assert!(adopted.profile_pending.guestbook_mode.is_empty());
    }

    #[test]
    fn notes_are_one_clean_line_without_links() {
        assert_eq!(clean_note("  Great\ncall!\t "), "Great call!");
        let long = "x".repeat(rusttalk_core::guestbook::NOTE_CHARS + 10);
        assert_eq!(
            clean_note(&long).chars().count(),
            rusttalk_core::guestbook::NOTE_CHARS
        );
        assert!(note_problem("see https://example.org").is_some());
        assert_eq!(
            received_note("Thanks 👋".as_bytes()).as_deref(),
            Some("Thanks 👋")
        );
        assert_eq!(received_note(b"   "), None);
        assert_eq!(received_note(b"\xff\xfe"), None);
        assert_eq!(received_note(b"join discord.gg/abc"), None);
    }

    #[test]
    fn migration_takes_the_most_used_name_and_keeps_the_others() {
        let (a, b, c, d, e) = (server(1), server(2), server(3), server(4), server(5));
        let mut me = Settings::default();
        let names = [
            (&a, Some(Some("Boss"))),
            (&b, Some(Some("Ann"))),
            (&c, Some(Some("Ann"))),
            (&d, Some(None)),
            (&e, None),
        ];
        assert!(me.migrate(&names));
        assert_eq!(me.display_name, "Ann");
        assert_eq!(me.name_overrides, [a.to_string(), e.to_string()]);
        // The server without a name gets the default; nothing else is sent.
        assert_eq!(
            me.profile_pending.name.keys().collect::<Vec<_>>(),
            [d.as_str()]
        );
        assert!(!me.migrate(&names));
        // Nothing to go by: no default yet.
        assert!(!Settings::default().migrate(&[(&a, Some(None)), (&b, None)]));
        // A tie goes to the first server.
        let mut tie = Settings::default();
        tie.migrate(&[(&a, Some(Some("X"))), (&b, Some(Some("Y")))]);
        assert_eq!(tie.display_name, "X");
    }

    #[test]
    fn bios_keep_eight_lines_and_190_characters() {
        let long = "a\n".repeat(12);
        assert_eq!(fit_bio(&long).lines().count(), BIO_LINES);
        let emoji = "😀".repeat(300);
        assert_eq!(fit_bio(&emoji).chars().count(), BIO_CHARS);
        assert!(fit_bio(&emoji).len() <= rusttalk_core::keys::SMALL_METADATA);
        // The editor keeps a trailing newline while typing; saving trims it.
        assert_eq!(fit_bio("hi\n"), "hi\n");
        assert_eq!(clean_bio("  hi :wave:\n\n"), "hi :wave:");
    }
}
