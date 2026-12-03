//! Friend messages that wait on this device until they can go out: for the DM's
//! key, or until a failed send may be tried again.

use std::time::Instant;

/// One message waiting to go out, with the DM channel that needs its key and the
/// person it is meant for.
struct Waiting<T> {
    channel: [u8; 32],
    person: [u8; 32],
    item: T,
    not_before: Option<Instant>,
}

/// Friend messages waiting to go out, one per person (the newest said). Shared so
/// the app's network thread and the end-to-end test drive the same queue.
pub struct FriendQueue<T> {
    waiting: Vec<Waiting<T>>,
}

impl<T> Default for FriendQueue<T> {
    fn default() -> Self {
        Self {
            waiting: Vec::new(),
        }
    }
}

impl<T> FriendQueue<T> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Something new said to `person`: it replaces what still waited for them, so a
    /// cancel made offline means the request never goes out.
    pub fn park(
        &mut self,
        channel: [u8; 32],
        person: [u8; 32],
        item: T,
        not_before: Option<Instant>,
    ) {
        self.drop_person(&person);
        self.waiting.push(Waiting {
            channel,
            person,
            item,
            not_before,
        });
    }

    /// Forget what still waited for `person`.
    pub fn drop_person(&mut self, person: &[u8; 32]) {
        self.waiting.retain(|waiting| waiting.person != *person);
    }

    /// Whether anything still waits for `person`.
    pub fn waiting(&self, person: &[u8; 32]) -> bool {
        self.waiting.iter().any(|waiting| waiting.person == *person)
    }

    /// When a failed send may be tried again, if anything waits for that.
    pub fn next_retry(&self) -> Option<Instant> {
        self.waiting
            .iter()
            .filter_map(|waiting| waiting.not_before)
            .min()
    }

    /// Takes the ones to send now, in the order parked. A failed one goes when its
    /// retry is due; one still waiting for a key goes when the key is here.
    pub fn due(&mut self, now: Instant, keyed: impl Fn(&[u8; 32]) -> bool) -> Vec<T> {
        let (due, waiting) = std::mem::take(&mut self.waiting)
            .into_iter()
            .partition(|waiting| match waiting.not_before {
                Some(at) => at <= now,
                None => keyed(&waiting.channel),
            });
        self.waiting = waiting;
        due.into_iter().map(|waiting| waiting.item).collect()
    }
}
