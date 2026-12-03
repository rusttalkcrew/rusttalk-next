//! Friend messages (a request, an answer, a cancel) sent but not yet confirmed by
//! any server, kept on this device only (`friend_outbox.json`). One that waits for
//! the DM's key, fails, or is cut off by a restart goes out again whenever a server
//! comes online, and Friends says "Waiting to send" until one server has it.

use std::path::PathBuf;

use rusttalk_core::client::FriendSignal;
use serde::{Deserialize, Serialize};

use crate::server::Id;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub person: Id,
    /// The message ID: the same on every server and every try, so a copy that did
    /// arrive isn't taken for a new one.
    pub id: Id,
    signal: u8,
    /// When it was said, Unix ms.
    pub at: u64,
}

impl Entry {
    pub fn signal(&self) -> Option<FriendSignal> {
        use FriendSignal as S;
        [S::Request, S::Accept, S::Decline, S::Cancel, S::Remove]
            .into_iter()
            .find(|signal| *signal as u8 == self.signal)
    }
}

#[derive(Default)]
pub struct Outbox {
    list: Vec<Entry>,
    path: Option<PathBuf>,
}

impl Outbox {
    pub fn open(path: PathBuf) -> Self {
        let list = crate::load_json(&path).unwrap_or_else(|error| {
            tracing::warn!(error = %format_args!("{error:#}"), "friend outbox unreadable");
            Vec::new()
        });
        Self {
            list,
            path: Some(path),
        }
    }

    /// Something new said to `person`: it replaces what still waited for them, so a
    /// cancel made offline means the request never goes out.
    pub fn add(&mut self, person: Id, id: Id, signal: FriendSignal, at: u64) {
        self.list.retain(|entry| entry.person != person);
        self.list.push(Entry {
            person,
            id,
            signal: signal as u8,
            at,
        });
        self.save();
    }

    /// A server has message `id` to `person`: it no longer waits.
    pub fn delivered(&mut self, person: &Id, id: &Id) {
        let before = self.list.len();
        (self.list).retain(|entry| !(entry.person == *person && entry.id == *id));
        if self.list.len() != before {
            self.save();
        }
    }

    pub fn waiting(&self, person: &Id) -> bool {
        self.list.iter().any(|entry| entry.person == *person)
    }

    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.list.iter()
    }

    fn save(&self) {
        let Some(path) = &self.path else {
            return;
        };
        let dir = path.parent().expect("in the data folder");
        if let Err(error) = rusttalk_core::client::save_json(dir, path, &self.list) {
            tracing::warn!(error = %format_args!("{error:#}"), "saving the friend outbox failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_until_delivered_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("friend_outbox.json");
        let ann = [1; 32];
        let mut outbox = Outbox::open(path.clone());
        outbox.add(ann, [7; 32], FriendSignal::Request, 5);
        let again = Outbox::open(path.clone());
        assert!(again.waiting(&ann), "kept over a restart");
        assert_eq!(
            again.entries().next().unwrap().signal(),
            Some(FriendSignal::Request)
        );
        // Another message's delivery doesn't count.
        outbox.delivered(&ann, &[8; 32]);
        assert!(outbox.waiting(&ann));
        outbox.delivered(&ann, &[7; 32]);
        assert!(!outbox.waiting(&ann));
        assert!(!Outbox::open(path).waiting(&ann));
    }

    #[test]
    fn a_cancel_replaces_the_request() {
        let mut outbox = Outbox::default();
        let ann = [1; 32];
        outbox.add(ann, [7; 32], FriendSignal::Request, 5);
        outbox.add(ann, [9; 32], FriendSignal::Cancel, 6);
        let left: Vec<_> = outbox.entries().map(|e| (e.id, e.signal())).collect();
        assert_eq!(left, [([9; 32], Some(FriendSignal::Cancel))]);
    }
}
