//! Guestbooks (#786) on the wire: loading the notes I may see, writing my own,
//! removing and approving.

use std::collections::HashSet;

use rusttalk_core::{
    auth::{decode, decode_bytes},
    client::KeyClient,
    guestbook::Refused,
    keys::Metadata,
};
use url::Url;

use super::{Ctx, Update};
use crate::server::Id;

/// A note as shown: who wrote it, the readable text, when, and whether others see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub writer: Id,
    /// The device that signed it, so the note goes once that device is revoked.
    pub device: Id,
    pub text: String,
    pub written_at: i64,
    pub approved: bool,
    /// The writer device's signature, which names this exact note when approving it.
    pub signature: String,
}

/// A change to a guestbook.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// Write or replace my note.
    Write(String),
    /// Withdraw my note, delete one from my guestbook, or remove one as a moderator.
    Remove(Id),
    /// Show a waiting note in my guestbook: the writer's, with this signature.
    Approve(Id, String),
}

/// What a server connection remembers about the guestbooks it loaded.
#[derive(Default)]
pub(super) struct Tracked {
    /// Guestbooks with notes under a space key I didn't hold yet, until keys arrive.
    pub waiting: HashSet<Id>,
    /// The writer devices of notes shown, so a revocation can take their notes away.
    pub devices: HashSet<(Id, Id)>,
}

impl Tracked {
    /// The shown devices that are revoked now; they are forgotten here.
    pub fn revoked(&mut self, revoked: impl Fn(&Id, &Id) -> bool) -> Vec<(Id, Id)> {
        let gone: Vec<_> = (self.devices.iter())
            .filter(|(writer, device)| revoked(writer, device))
            .copied()
            .collect();
        gone.iter().for_each(|pair| _ = self.devices.remove(pair));
        gone
    }
}

/// The notes of `owner`'s guestbook I can read; unreadable ones are left out. A note
/// sealed under a space key I don't hold yet puts the guestbook in `tracked.waiting`,
/// to be loaded again once keys arrive.
pub(super) async fn load(
    ctx: &Ctx,
    url: &Url,
    client: &KeyClient<'_>,
    tracked: &mut Tracked,
    owner: Id,
) {
    let notes = match client.guestbook(&owner).await {
        Ok(notes) => {
            let notes = readable(client, &mut tracked.waiting, owner, &notes);
            (tracked.devices).extend(notes.iter().map(|note| (note.writer, note.device)));
            Some(notes)
        }
        Err(error) => {
            tracing::warn!(error = %format_args!("{error:#}"), "loading a guestbook failed");
            None
        }
    };
    ctx.send(Update::Guestbook(url.clone(), owner, notes));
}

fn readable(
    client: &KeyClient<'_>,
    waiting: &mut HashSet<Id>,
    owner: Id,
    notes: &[rusttalk_core::guestbook::Note],
) -> Vec<Note> {
    let mut opened = Vec::new();
    for (writer, note) in firsts(owner, notes) {
        let epoch = (decode_bytes(&note.note_ct).ok())
            .and_then(|bytes| Metadata::GuestbookNote.epoch(&bytes).ok());
        if epoch.is_some_and(|epoch| client.key(client.space(), epoch).is_none()) {
            waiting.insert(owner);
            continue;
        }
        if let Some(note) = open(client, owner, writer, note) {
            opened.push(note);
        }
    }
    opened
}

/// Only the first listed note per writer, and never the owner's own: a server can't line
/// up a writer's old and new signed versions side by side.
fn firsts(
    owner: Id,
    notes: &[rusttalk_core::guestbook::Note],
) -> impl Iterator<Item = (Id, &rusttalk_core::guestbook::Note)> {
    let mut writers = HashSet::new();
    (notes.iter())
        .filter_map(|note| Some((decode::<32>(&note.writer).ok()?, note)))
        .filter(move |(writer, _)| *writer != owner && writers.insert(*writer))
}

fn open(
    client: &KeyClient<'_>,
    owner: Id,
    writer: Id,
    note: &rusttalk_core::guestbook::Note,
) -> Option<Note> {
    let text = client.open_guestbook_note(&owner, note).ok()?;
    Some(Note {
        writer,
        device: decode::<32>(&note.writer_device).ok()?,
        text: crate::profile::received_note(&text)?,
        written_at: note.written_at,
        approved: note.approved,
        signature: note.signature.clone(),
    })
}

/// Send `change` to `owner`'s guestbook. The owner's `member_changed` notice brings
/// the result, so nothing is reloaded here.
pub(super) async fn change(
    ctx: &Ctx,
    url: &Url,
    client: &KeyClient<'_>,
    owner: Id,
    change: Change,
) {
    let result = match &change {
        Change::Write(text) => client.write_guestbook_note(&owner, text.as_bytes()).await,
        Change::Remove(writer) => client.remove_guestbook_note(&owner, writer).await,
        Change::Approve(writer, signature) => {
            client.approve_guestbook_note(writer, signature).await
        }
    };
    if matches!(change, Change::Write(_)) {
        ctx.send(Update::GuestbookWritten(url.clone(), owner, result.is_ok()));
    }
    if let Err(error) = result {
        tracing::warn!(error = %format_args!("{error:#}"), "changing a guestbook failed");
        let code = error.downcast_ref::<Refused>().map(|r| r.code.as_str());
        ctx.send(Update::Failed(refusal(code).into()));
    }
}

fn refusal(code: Option<&str>) -> &'static str {
    match code {
        Some("guestbook_full") => t!("guestbook.full"),
        Some("guestbook_off") => t!("guestbook.closed"),
        Some("timed_out") => t!("guestbook.timed_out"),
        Some("note_changed") => t!("guestbook.changed"),
        _ => t!("guestbook.failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_note_per_writer_and_none_from_the_owner() {
        use rusttalk_core::auth::encode;
        let note = |writer: u8, ct: &str| rusttalk_core::guestbook::Note {
            writer: encode(&[writer; 32]),
            note_ct: ct.into(),
            written_at: 0,
            approved: true,
            writer_device: String::new(),
            certificate: String::new(),
            signature: String::new(),
        };
        let mut listed = [
            note(2, "new"),
            note(1, "mine"),
            note(2, "old"),
            note(9, "garbled"),
            note(3, "c"),
        ];
        listed[3].writer = "not base64!".into();
        let kept: Vec<_> = firsts([1; 32], &listed)
            .map(|(writer, note)| (writer[0], note.note_ct.as_str()))
            .collect();
        assert_eq!(kept, [(2, "new"), (3, "c")]);
    }

    #[test]
    fn only_revoked_devices_that_wrote_shown_notes_are_reported_once() {
        let mut tracked = Tracked::default();
        tracked
            .devices
            .extend([([2; 32], [20; 32]), ([3; 32], [30; 32])]);
        let revoked = |_: &Id, device: &Id| *device == [20; 32] || *device == [99; 32];
        assert_eq!(tracked.revoked(revoked), [([2; 32], [20; 32])]);
        assert!(tracked.revoked(revoked).is_empty());
        assert_eq!(tracked.devices.len(), 1);
    }

    #[test]
    fn refusals_say_why() {
        assert_eq!(refusal(Some("guestbook_full")), t!("guestbook.full"));
        assert_eq!(refusal(Some("guestbook_off")), t!("guestbook.closed"));
        assert_eq!(refusal(Some("note_changed")), t!("guestbook.changed"));
        assert_eq!(refusal(None), t!("guestbook.failed"));
    }
}
