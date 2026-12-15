#[cfg(test)]
mod reconnect_tests;
mod rotation;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use crate::{
    auth::{InviteLink, Session, decode, decode_bytes, encode},
    identity::{
        DeviceCertificate, DeviceIdentity, IdentityError, PUBLIC_CERT_LEN, PersonId, PqCertificate,
        fingerprint,
    },
    keys::{
        self, EnvelopeContext, Event, Excluded, Key, KeyError, KeyState, Kind, MemberDevice,
        Metadata, Scope, ScopeState,
    },
    pinned_tls,
    presence::{Status, Update},
};
use anyhow::{Context, Result, ensure};
use futures_util::{FutureExt, Sink, SinkExt, Stream, StreamExt};
use rand::{SeedableRng, rngs::StdRng, seq::SliceRandom};
use reqwest::{Method, RequestBuilder, Response, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_tungstenite::tungstenite::Message;

use super::{MessageBody, Server, chat::Opened};
use crate::messages::KeyLink;

type EventStream = pinned_tls::Socket;

/// A quiet event socket is pinged after this long; no frame within `PONG_WAIT` after the
/// ping means the link went half-open (sleep, NAT timeout), so the stream ends with an error
/// and the caller reconnects and resumes.
const PING_AFTER: Duration = Duration::from_secs(20);
const PONG_WAIT: Duration = Duration::from_secs(10);

/// When the event socket last carried a frame, and the ping sent since. Kept on the client
/// rather than in the read future: `serve` drops and recreates that future whenever another
/// `select!` arm wins (every 2 s in a call), which must not push these deadlines back.
struct Keepalive {
    last_frame: tokio::time::Instant,
    /// When the ping became due and went out; the answer is due `PONG_WAIT` later.
    ping_sent: Option<tokio::time::Instant>,
    /// The ping frame is in the socket's write buffer, so a recreated future only flushes it.
    ping_queued: bool,
}

impl Keepalive {
    fn new() -> Self {
        Self {
            last_frame: tokio::time::Instant::now(),
            ping_sent: None,
            ping_queued: false,
        }
    }

    /// Any frame proves the link is alive, as a pong does.
    fn heard(&mut self) {
        *self = Self::new();
    }
}

/// What `next_step` found: an update to hand out, or queued events that need a key sync first.
pub enum Step {
    Update(Update),
    /// Call `sync_queued`, then ask again.
    Sync,
    /// The pause before wrapping keys for other devices, or the wait for this device's
    /// turn to rotate a key, is over (see `defer_wraps`): call `sync`, then ask again.
    /// Nothing queued waits on it, so a failure needn't end the connection; the work is
    /// tried again later.
    Wrap,
}

type HistoricalDevice = ([u8; 32], [u8; 32], [u8; 32]);

/// A device's PQ tail as fetched (#803): the `pq_id` it was fetched for, and the tail's
/// SHA-256 with the v3 certificate, or `None` when it was missing or didn't verify.
/// Fetched again only when the listed `pq_id` changes.
type Tail = (String, Option<([u8; 32], PqCertificate)>);

/// How a key is wrapped for one device (#803).
enum Wrap {
    Hybrid(Box<PqCertificate>),
    Classic,
    /// The device is pinned to a PQ key this server doesn't show: never wrap classic to it.
    Refused,
}

/// One counter for every client's device list and for learned removals, so a value from
/// `KeyClient::devices_generation` never repeats, even across reconnects.
static DEVICES_CHANGED: AtomicU64 = AtomicU64::new(0);
/// The counter's value when this process last learned a device removal.
static REVOKED_AT: AtomicU64 = AtomicU64::new(0);

fn next_devices_generation() -> u64 {
    DEVICES_CHANGED.fetch_add(1, Ordering::Relaxed) + 1
}

/// A removal was saved: `devices()` now leaves that device out on every connection.
pub(super) fn device_revoked() {
    REVOKED_AT.fetch_max(next_devices_generation(), Ordering::Release);
}
/// A verified epoch key, its envelope, the person and device that wrapped it, its
/// commitment, and whether that commitment names the pinned pair (a DM key made for them).
#[derive(Clone)]
struct HeldKey {
    key: Key,
    envelope: String,
    sender: PersonId,
    sender_device: [u8; 32],
    commitment: [u8; 32],
    excluded: Excluded,
    pair_bound: bool,
}

/// A copy of what one connection verified, for the next connection of the same device
/// to the same server, so a reconnect doesn't open every envelope and check every
/// certificate again. Only read: nothing flows back into a live client. A key is
/// reused only when the new connection's first key sync lists the very same envelope
/// again (see `carried_key`); certificate checks only for identical bytes and person.
/// Revocations are never cached.
#[derive(Default)]
pub struct Verified {
    /// The server, person, device signing key and device agreement key this is for.
    owner: Option<[[u8; 32]; 4]>,
    keys: HashMap<(Scope, i64), HeldKey>,
    certificates: HashMap<(PersonId, Vec<u8>), DeviceCertificate>,
    tails: HashMap<String, Tail>,
}

/// Wraps between refreshes of the still-missing set.
const WRAP_BATCH: usize = 20;
/// Wraps posted at once.
const WRAP_POSTS: usize = 4;
/// The longest a 429 puts the rest of the wraps off for.
const WRAP_SLOW_DOWN_MAX: Duration = Duration::from_secs(60);

/// The window that shared key work (a rotation, or wraps for a device) is spread over,
/// one turn per device, and the fewest turns it is cut into: 250 ms apart in small groups.
const TURN_MAX: Duration = Duration::from_secs(3);
const TURNS: u32 = 12;
/// Fetches of the key state that one sync makes again because it rejected an envelope.
const REJECT_REFETCHES: u32 = 3;

/// Names a listed envelope by its slot, sender and bytes.
fn rejection_id(wrapped: &keys::WrappedKey) -> [u8; 32] {
    let need = &wrapped.need;
    Sha256::new()
        .chain_update(serde_json::to_vec(&(need.scope, need.epoch)).unwrap_or_default())
        .chain_update(wrapped.sender.as_bytes())
        .chain_update([0])
        .chain_update(wrapped.envelope.as_bytes())
        .finalize()
        .into()
}

/// How long this device waits before taking shared key work. Every member ranks the
/// devices by the same hash of `task`, so the first online one acts and the rest find the
/// work done instead of all racing it. The turns are spread evenly over `TURN_MAX`, so if
/// the first devices in line are offline, the next ones still go one after another.
fn turn_delay<'a>(task: &[u8], me: &str, devices: impl Iterator<Item = &'a str>) -> Duration {
    let place = |device: &str| -> [u8; 32] {
        Sha256::new()
            .chain_update(b"rusttalk-key-turn-v1")
            .chain_update(task)
            .chain_update(device)
            .finalize()
            .into()
    };
    let mine = place(me);
    let (mut ahead, mut others) = (0u32, 0u32);
    for device in devices.filter(|d| *d != me) {
        others = others.saturating_add(1);
        ahead = ahead.saturating_add(u32::from(place(device) < mine));
    }
    TURN_MAX * ahead / others.saturating_add(1).max(TURNS)
}

fn turn_task(kind: &[u8], scope: Scope, epoch: i64, device: &str) -> Vec<u8> {
    [kind, &scope.id, &epoch.to_le_bytes(), device.as_bytes()].concat()
}

/// An authenticated client with a live event stream and an in-memory epoch key store.
pub struct KeyClient<'a> {
    pub(super) server: &'a Server,
    /// The authenticated device identity.
    pub identity: &'a DeviceIdentity,
    pub(super) revocations: &'a super::revocations::Revocations,
    changes: tokio::sync::watch::Receiver<()>,
    checked_removals: bool,
    create_protected_epochs: bool,
    update_required: HashSet<Scope>,
    rotation_retry: Option<std::time::Instant>,
    own_revocations_changed: bool,
    session: Session,
    events: EventStream,
    keepalive: Keepalive,
    /// Each verified key with its envelope, the person whose device wrapped it, and
    /// its epoch commitment.
    keys: HashMap<(Scope, i64), HeldKey>,
    /// Keys the previous connection held, until the first key sync has checked
    /// which of them the server still lists unchanged (see `Verified`).
    carried: Option<HashMap<(Scope, i64), HeldKey>>,
    /// What this device knows about each DM channel, pinned once seen so the server
    /// can't relabel it. A DM key is only taken from, and wrapped to, those two people.
    pub(super) dms: HashMap<[u8; 32], DmPin>,
    /// Channels with slow mode on, from the app's last catalog: messages there say
    /// whether they are follow-ups (see `chat::follow_up`).
    pub slow_mode: HashSet<[u8; 32]>,
    /// The saved pins were lost: DMs not pinned yet are blocked, not trusted on first use.
    pins_lost: bool,
    /// DM epochs not yet trusted that this session tried to recover: attempts and
    /// when to try again, so a refusal isn't retried in a loop but a delay is.
    rekeyed: HashMap<([u8; 32], i64), (u32, std::time::Instant)>,
    /// Timer-driven syncs that failed in a row, to back off their retries too.
    rekey_failures: u32,
    /// See `defer_wraps`.
    defer_wraps: bool,
    /// When the deferred wrap pause ends.
    wrap_at: Option<std::time::Instant>,
    /// Until when a 429 asked this device not to wrap; the sync after it wraps the rest.
    wrap_cooldown: Option<std::time::Instant>,
    /// Passes in a row asked to slow down before any wrap went out, to back off.
    wrap_slow_downs: u32,
    /// This device's turn for the rotation of a scope's epoch, and whether a sync left it
    /// for `next_step` to wake up for (with `defer_wraps`).
    rotate_at: Option<(Scope, i64, std::time::Instant)>,
    rotate_held: bool,
    /// Key links opened in each pinned DM, sent by one of its two people: the epoch
    /// each was sent in, and the link.
    pub(super) links: HashMap<[u8; 32], Vec<(i64, KeyLink)>>,
    pub(super) devices: HashMap<String, DeviceCertificate>,
    /// Changes whenever `devices` does, for `devices_generation`.
    devices_generation: u64,
    pub(super) historical_devices: HashMap<HistoricalDevice, DeviceCertificate>,
    /// Certificates whose signature this session already checked, keyed by the person
    /// they are listed for and their exact bytes. Holds only the server's latest list.
    verified: HashMap<(PersonId, Vec<u8>), DeviceCertificate>,
    /// Each listed device's `pq_id`, from the latest directory.
    pq_ids: HashMap<String, String>,
    tails: HashMap<String, Tail>,
    /// Devices this connection already logged a refused wrap for.
    pq_refused: HashSet<String>,
    rotations: rotation::Rotations,
    rotation_save_pending: bool,
    former_devices: HashSet<(PersonId, [u8; 32])>,
    scopes: Vec<ScopeState>,
    pub(super) opened: HashMap<[u8; 32], Opened>,
    /// Received events not yet returned, and whether key state must sync before returning them.
    queued: VecDeque<Update>,
    stale: bool,
    closed: bool,
    /// The server's close reason after the event stream terminates.
    pub close_reason: Option<String>,
}

impl<'a> KeyClient<'a> {
    /// Open the pinned event stream and reconcile envelope and device state.
    pub async fn connect(
        server: &'a Server,
        identity: &'a DeviceIdentity,
        session: &Session,
    ) -> Result<Self> {
        Self::connect_with_dms(server, identity, session, Some(HashMap::new())).await
    }

    /// Like `connect`, with the DM pins saved earlier, so the first key sync already
    /// applies them. `None` when they couldn't be read: DMs are then blocked.
    pub async fn connect_with_dms(
        server: &'a Server,
        identity: &'a DeviceIdentity,
        session: &Session,
        dms: Option<HashMap<[u8; 32], DmPin>>,
    ) -> Result<Self> {
        Self::connect_after(server, identity, session, dms, &Verified::default()).await
    }

    /// Like `connect_with_dms`, reusing what an earlier connection verified (see
    /// `Verified`).
    pub async fn connect_after(
        server: &'a Server,
        identity: &'a DeviceIdentity,
        session: &Session,
        dms: Option<HashMap<[u8; 32], DmPin>>,
        earlier: &Verified,
    ) -> Result<Self> {
        let events = pinned_tls::events_socket(server.known_server(), &session.token).await?;
        Self::start(server, identity, session, dms, events, earlier).await
    }

    async fn start(
        server: &'a Server,
        identity: &'a DeviceIdentity,
        session: &Session,
        dms: Option<HashMap<[u8; 32], DmPin>>,
        events: EventStream,
        earlier: &Verified,
    ) -> Result<Self> {
        Self::start_with(server, identity, session, dms, events, earlier, false).await
    }

    /// `start`, deferring wraps and rotation turns from the first sync on (see
    /// `defer_wraps`), so a reconnect doesn't wait for this device's turn to rotate.
    async fn start_with(
        server: &'a Server,
        identity: &'a DeviceIdentity,
        session: &Session,
        dms: Option<HashMap<[u8; 32], DmPin>>,
        events: EventStream,
        earlier: &Verified,
        defer_wraps: bool,
    ) -> Result<Self> {
        let mut client = Self::from_stream(server, identity, session, dms, events)?;
        client.defer_wraps = defer_wraps;
        if earlier.owner == Some(client.owner()) {
            client.carried = Some(earlier.keys.clone());
            client.verified = earlier.certificates.clone();
            client.tails = earlier.tails.clone();
        }
        if server.hybrid_wraps
            && let Err(error) = (client.revocations).saw_hybrid(&server.known_server().server_id)
        {
            tracing::warn!(%error, "couldn't save that this server takes PQ wraps");
        }
        client.sync_inner(true, false).await?;
        Ok(client)
    }

    /// From now on, wrapping keys for other devices and waiting for this device's turn to
    /// rotate a key wait for a timer `next_step` returns `Step::Wrap` for, instead of
    /// pausing inside `sync`, so a loop polling `next_step` keeps handling everything else
    /// meanwhile.
    pub fn defer_wraps(&mut self) {
        self.defer_wraps = true;
    }

    /// A copy of what this connection verified, for the next one (see `Verified`).
    pub fn verified(&self) -> Verified {
        Verified {
            owner: Some(self.owner()),
            keys: self.keys.clone(),
            certificates: self.verified.clone(),
            tails: self.tails.clone(),
        }
    }

    fn owner(&self) -> [[u8; 32]; 4] {
        let cert = &self.identity.certificate;
        [
            self.server.known_server().server_id,
            *cert.person_id(),
            cert.signing_key().to_bytes(),
            *cert.agreement_key(),
        ]
    }

    /// The key the previous connection took from this same envelope, sent by the same
    /// device and person for the same commitment: opening it again gives the same key,
    /// so that is skipped. The sender must still be listed and not removed, exactly
    /// as for an envelope opened fresh.
    fn carried_key(
        &mut self,
        slot: (Scope, i64),
        envelope: &str,
        commitment: &[u8; 32],
        sender: &str,
    ) -> Option<Key> {
        let sender = self.device(sender)?;
        let (person, device) = (*sender.person_id(), sender.signing_key().to_bytes());
        let held = self.carried.as_mut()?.remove(&slot)?;
        (held.envelope == envelope
            && held.commitment == *commitment
            && held.sender == person
            && held.sender_device == device)
            .then_some(held.key)
    }

    fn from_stream(
        server: &'a Server,
        identity: &'a DeviceIdentity,
        session: &Session,
        dms: Option<HashMap<[u8; 32], DmPin>>,
        events: EventStream,
    ) -> Result<Self> {
        let revocations = server
            .revocations
            .as_ref()
            .context("key sync needs a connected profile")?;
        let create_protected_epochs = server.protocol >= 3;
        Ok(Self {
            server,
            identity,
            revocations,
            changes: revocations.changes(),
            checked_removals: false,
            create_protected_epochs,
            update_required: Default::default(),
            rotation_retry: None,
            own_revocations_changed: false,
            session: session.clone(),
            events,
            keepalive: Keepalive::new(),
            keys: HashMap::new(),
            carried: None,
            pins_lost: dms.is_none(),
            dms: dms.unwrap_or_default(),
            slow_mode: HashSet::new(),
            rekeyed: HashMap::new(),
            rekey_failures: 0,
            defer_wraps: false,
            wrap_at: None,
            wrap_cooldown: None,
            wrap_slow_downs: 0,
            rotate_at: None,
            rotate_held: false,
            links: HashMap::new(),
            devices: HashMap::new(),
            devices_generation: next_devices_generation(),
            historical_devices: HashMap::new(),
            verified: HashMap::new(),
            pq_ids: HashMap::new(),
            tails: HashMap::new(),
            pq_refused: HashSet::new(),
            rotations: if create_protected_epochs {
                rotation::Rotations::load(
                    &revocations.rotation_file(&server.known_server().server_id),
                )?
            } else {
                Default::default()
            },
            rotation_save_pending: false,
            former_devices: Default::default(),
            scopes: Vec::new(),
            opened: HashMap::new(),
            queued: VecDeque::new(),
            stale: false,
            closed: false,
            close_reason: None,
        })
    }

    /// Return the expiry time of the active bearer token as Unix seconds.
    pub fn expires_at(&self) -> i64 {
        self.session.expires_at
    }

    /// Reauthenticate and replace the event socket after a service restart.
    /// Keep trusted DM pins; a transport failure must not reset their trust boundary.
    pub async fn reconnect(&mut self) -> Result<()> {
        let session: Session = self
            .server
            .sign_in(self.identity, None)
            .await?
            .error_for_status()?
            .json()
            .await?;
        let events = pinned_tls::events_socket(self.server.known_server(), &session.token).await?;
        self.resume(&session, events).await
    }

    /// Replace this client with a new connection on `events`, reusing what this one
    /// verified. Until that connection's key sync succeeds, this client stays exactly
    /// as it was, also when the sync fails or this future is dropped.
    async fn resume(&mut self, session: &Session, events: EventStream) -> Result<()> {
        let pins = (!self.pins_lost).then(|| self.dms.clone());
        let earlier = self.verified();
        let defer = self.defer_wraps;
        let next = Self::start_with(
            self.server,
            self.identity,
            session,
            pins,
            events,
            &earlier,
            defer,
        );
        *self = next.await?;
        Ok(())
    }

    /// Rotate the bearer token on the current session, keeping the event stream open.
    pub async fn refresh(&mut self) -> Result<()> {
        self.session = self.server.refresh(&self.session).await?;
        Ok(())
    }

    /// Build an authenticated API request for the pinned server.
    pub fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.server
            .request(method, path)
            .bearer_auth(&self.session.token)
    }

    /// An owned handle for file transfers that run in their own task.
    pub fn file_client(&self) -> super::FileClient {
        super::FileClient::new(self.server.clone(), self.session.token.clone())
    }

    /// Borrow this pinned server and its current session for device sync.
    pub fn sync_peer(&self) -> super::sync::Peer<'_> {
        (self.server, &self.session)
    }

    /// Return this server’s space scope.
    pub fn space(&self) -> Scope {
        Scope {
            kind: Kind::Space,
            id: self.server.known_server().server_id,
        }
    }

    /// Borrow a verified key for any known epoch of a readable scope.
    pub fn key(&self, scope: Scope, epoch: i64) -> Option<&Key> {
        self.keys.get(&(scope, epoch)).map(|held| &held.key)
    }

    /// The newest epoch the server lists for a scope, whether its key is held here or not.
    pub fn latest_epoch(&self, scope: Scope) -> Option<i64> {
        (self.scopes.iter())
            .filter(|state| state.scope == scope)
            .map(|state| state.epoch)
            .max()
    }

    /// The commitment of every verified epoch key held for a scope.
    #[cfg(feature = "voice")]
    pub(super) fn held_commitments(&self, scope: Scope) -> impl Iterator<Item = (i64, [u8; 32])> {
        self.keys
            .iter()
            .filter(move |((held, _), _)| *held == scope)
            .map(|((_, epoch), held)| (*epoch, held.commitment))
    }

    /// Every verified epoch key held for a scope.
    #[cfg(feature = "voice")]
    pub(super) fn epoch_keys(&self, scope: Scope) -> impl Iterator<Item = (i64, &Key)> {
        self.keys
            .iter()
            .filter(move |((held, _), _)| *held == scope)
            .map(|((_, epoch), held)| (*epoch, &held.key))
    }

    /// Seal metadata with the current space key and return base64url ciphertext.
    pub fn encrypt_metadata(&self, kind: Metadata, id: &[u8], plaintext: &[u8]) -> Result<String> {
        let (epoch, key) = self.current_space()?;
        Ok(encode(&kind.seal(
            &self.server.known_server().server_id,
            id,
            epoch,
            key,
            plaintext,
        )?))
    }

    /// Open base64url metadata with the space key for its recorded epoch.
    pub fn decrypt_metadata(&self, kind: Metadata, id: &[u8], encoded: &str) -> Result<Vec<u8>> {
        let bytes = decode_bytes(encoded)?;
        let epoch = kind.epoch(&bytes)?;
        let key = self
            .key(self.space(), epoch)
            .context("missing metadata key")?;
        Ok(kind.open(&self.server.known_server().server_id, id, key, &bytes)?)
    }

    /// Whether the current space key is here, so names can be encrypted.
    pub fn has_space_key(&self) -> bool {
        self.current_space().is_ok()
    }

    fn current_space(&self) -> Result<(i64, &Key)> {
        self.current_key(self.space())
    }

    /// The latest verified key once the scope is ready for use.
    pub fn current_key(&self, scope: Scope) -> Result<(i64, &Key)> {
        ensure!(
            !self.create_protected_epochs
                || (self.checked_removals && !self.changes.has_changed()?),
            "checking device removals"
        );
        ensure!(
            !self.update_required.contains(&scope),
            crate::messages::MessageError::ServerUpdateRequired
        );
        let current = self
            .scopes
            .iter()
            .find(|state| state.scope == scope && !state.rotate)
            .context("scope key unavailable or rotation pending")?;
        let held = self
            .keys
            .get(&(scope, current.epoch))
            .context("missing current scope key")?;
        ensure!(
            current.excluded.is_subset(&held.excluded)
                && self.rotations.covered(scope, &held.excluded),
            "waiting for device removal rotation"
        );
        Ok((current.epoch, &held.key))
    }

    /// Reconcile the current directory, missing envelopes and rotations. SQLite decides races.
    pub async fn sync(&mut self) -> Result<()> {
        self.sync_inner(false, false).await
    }

    /// `sync` for a caller that needs a scope's current key right away: a rotation
    /// waiting for this device's turn happens now instead, as it did before devices took
    /// turns. Should another device rotate at the same time, the server keeps one epoch
    /// and answers the other with `epoch_changed`; the loser takes the winner's key.
    pub async fn sync_now(&mut self) -> Result<()> {
        self.sync_inner(false, true).await
    }

    /// `sync`; `connecting` skips the pause before wrapping, as the needs found then
    /// are old and the other members had their turn. `urgent` skips the rotation turn.
    async fn sync_inner(&mut self, connecting: bool, urgent: bool) -> Result<()> {
        // The deferred pause or a 429's wait is over: this sync wraps right away.
        let now = std::time::Instant::now();
        let paused = (self.wrap_at).is_some_and(|at| at <= now);
        if paused {
            self.wrap_at = None;
        }
        let cooled = (self.wrap_cooldown).is_some_and(|at| at <= now);
        if cooled {
            self.wrap_cooldown = None;
        }
        let paused = paused || cooled;
        // This sync looks at any held rotation again, and holds it again if its turn
        // hasn't come.
        let held = std::mem::take(&mut self.rotate_held);
        let result = self.reconcile(connecting, paused, urgent).await;
        if result.is_err() {
            let now = std::time::Instant::now();
            let retry = now + backoff(1);
            // A failed sync keeps a held rotation: held until its turn, or, the turn
            // come, tried again a little later, so it isn't lost on a quiet server.
            let rotation_due = match self.rotate_at {
                Some((_, _, at)) if held && !self.rotate_held => {
                    self.rotate_held = at > now;
                    at <= now
                }
                _ => false,
            };
            // A failed sync tries the wraps again a little later, so they aren't lost.
            if paused || rotation_due {
                self.wrap_at = Some(self.wrap_at.map_or(retry, |at| at.min(retry)));
            }
        }
        result
    }

    async fn reconcile(&mut self, connecting: bool, paused: bool, urgent: bool) -> Result<()> {
        let mut waited = false;
        let mut attempted = HashSet::new();
        // Envelopes this sync rejected, so a server that keeps listing them can't make it
        // reject and fetch again for ever; and how often a rejection fetched again.
        let mut rejected = HashSet::new();
        let mut reject_refetches = 0;
        // Looping only because a wrap raced: a 429 now just puts the rest off.
        let mut wrap_race = false;
        loop {
            let after_wraps = std::mem::take(&mut wrap_race);
            let state = match self.key_state().await {
                Err(error) if after_wraps && let Some(wait) = slow_down(&error) => {
                    self.wrap_later(wait);
                    return Ok(());
                }
                state => state?,
            };
            // Fetched once each pass, when a step first needs it.
            let mut catalog = None;
            self.checked_removals = false;
            self.changes.borrow_and_update();
            let sibling = self.create_protected_epochs
                && self.find_rotations(&state.scopes, &mut catalog).await?;
            self.checked_removals = true;
            let missing: HashSet<_> = state
                .scopes
                .iter()
                .filter(|s| {
                    !self.rotations.covered(s.scope, &s.excluded)
                        || self
                            .keys
                            .get(&(s.scope, s.epoch))
                            .is_some_and(|held| !self.rotations.covered(s.scope, &held.excluded))
                })
                .map(|s| s.scope)
                .collect();
            if !missing.is_empty() && state.supports_exclusions && !waited {
                // Siblings get a head start. Every eligible online reader can take over.
                waited = true;
                let [a, b, ..] = *keys::random_key()?;
                let jitter = u64::from(u16::from_le_bytes([a, b])) % 1000;
                tokio::time::sleep(Duration::from_millis(if sibling {
                    jitter / 4
                } else {
                    250 + jitter
                }))
                .await;
                continue;
            }

            let mut refetch = false;
            let mut rejected_now = false;
            let mut learned = false;
            for wrapped in state.envelopes {
                let Some(sender) = self.device(&wrapped.sender) else {
                    // A directory change can overtake the key-state request.
                    continue;
                };
                if wrapped.excluded.contains(&keys::certificate_id(sender))
                    || wrapped
                        .excluded
                        .contains(&keys::certificate_id(&self.identity.certificate))
                {
                    continue;
                }
                let slot = (wrapped.need.scope, wrapped.need.epoch);
                if self
                    .keys
                    .get(&slot)
                    .is_some_and(|held| held.envelope == wrapped.envelope)
                {
                    continue;
                }
                if !rejected.is_empty() && rejected.contains(&rejection_id(&wrapped)) {
                    // Rejected already this sync: as if the server no longer listed it.
                    continue;
                }
                if !self.dm_allows(slot.0, sender.person_id()) {
                    // Not rejected: that would ask the same device to wrap it again.
                    tracing::warn!(
                        device = %fingerprint(sender.signing_key().as_bytes()),
                        "ignored a DM key from someone outside the DM"
                    );
                    continue;
                }
                let context = EnvelopeContext {
                    server_id: self.server.known_server().server_id,
                    scope: slot.0,
                    epoch: slot.1,
                    commitment: wrapped.commitment,
                };
                let sender = sender.clone();
                let carried = self.carried_key(
                    slot,
                    &wrapped.envelope,
                    &wrapped.commitment,
                    &wrapped.sender,
                );
                let mut opened = carried
                    .map_or_else(
                        || {
                            #[cfg(test)]
                            reconnect_tests::OPENS.with(|opens| opens.set(opens.get() + 1));
                            decode_bytes(&wrapped.envelope)
                                .map_err(|_| keys::KeyError::Encoding)
                                .and_then(|bytes| context.open(self.identity, &sender, &bytes))
                        },
                        Ok,
                    )
                    .map(|key| {
                        let bound = self.pair_bound(&context, &key, &wrapped.excluded);
                        (key, bound)
                    });
                // A DM commitment needs its pair: learn the DMs once, then try again.
                if let Ok((key, None)) = &opened
                    && slot.0.kind == Kind::Channel
                    && !learned
                {
                    learned = true;
                    let key = key.clone();
                    self.learn_dms(&mut catalog).await?;
                    let bound = self.pair_bound(&context, &key, &wrapped.excluded);
                    opened = Ok((key, bound));
                }
                // The DM may only have been learned just now: check the sender again.
                if !self.dm_allows(slot.0, sender.person_id()) {
                    tracing::warn!(
                        device = %fingerprint(sender.signing_key().as_bytes()),
                        "ignored a DM key from someone outside the DM"
                    );
                    continue;
                }
                match opened {
                    Ok((key, Some(bound))) => {
                        let person = *sender.person_id();
                        let entry = HeldKey {
                            key,
                            envelope: wrapped.envelope,
                            sender: person,
                            sender_device: sender.signing_key().to_bytes(),
                            commitment: wrapped.commitment,
                            excluded: wrapped.excluded,
                            pair_bound: bound,
                        };
                        self.keys.insert(slot, entry);
                    }
                    Ok((_, None)) if matches!(self.dms.get(&slot.0.id), Some(DmPin::Blocked)) => {
                        // A DM key for a pair this device can't name now; not rejected.
                    }
                    Ok((_, None)) => {
                        tracing::warn!(
                            reason = %keys::KeyError::Commitment,
                            device = %fingerprint(sender.signing_key().as_bytes()),
                            "rejected key envelope"
                        );
                        let reply = self.request(Method::POST, "/v1/keys/reject")
                            .json(&json!({"scope": slot.0, "epoch": slot.1, "sender": wrapped.sender, "envelope": wrapped.envelope}))
                            .send().await?;
                        key_state_raced(reply).await?;
                        rejected.insert(rejection_id(&wrapped));
                        rejected_now = true;
                    }
                    Err(error) => {
                        tracing::warn!(
                            reason = %error,
                            device = %fingerprint(sender.signing_key().as_bytes()),
                            "rejected key envelope"
                        );
                        let reply = self.request(Method::POST, "/v1/keys/reject")
                            .json(&json!({"scope": slot.0, "epoch": slot.1, "sender": wrapped.sender, "envelope": wrapped.envelope}))
                            .send().await?;
                        key_state_raced(reply).await?;
                        rejected.insert(rejection_id(&wrapped));
                        rejected_now = true;
                    }
                }
            }
            if rejected_now {
                if reject_refetches < REJECT_REFETCHES {
                    reject_refetches += 1;
                    refetch = true;
                } else if reject_refetches == REJECT_REFETCHES {
                    reject_refetches += 1;
                    tracing::warn!(
                        "the server keeps listing bad key envelopes; going on without them"
                    );
                }
            }
            let readable: HashSet<_> = state.scopes.iter().map(|state| state.scope).collect();
            self.keys.retain(|(scope, _), _| readable.contains(scope));
            // Carried keys the server didn't list again unchanged are gone.
            self.carried = None;
            self.historical_devices.retain(|(id, _, _), _| {
                readable.contains(&Scope {
                    kind: Kind::Channel,
                    id: *id,
                })
            });
            self.scopes = state.scopes;
            self.update_required = if state.supports_exclusions {
                Default::default()
            } else {
                missing.clone()
            };
            for current in &mut self.scopes {
                current.rotate |= missing.contains(&current.scope);
            }
            refetch |= self.rekey_dms().await?;

            // A rotation the server asked for reaches every online reader at once: take turns.
            let scheduled = (self.scopes.iter())
                .filter(|s| s.rotate && s.epoch > 0 && !missing.contains(&s.scope))
                .map(|s| (s.scope, s.epoch))
                .min_by_key(|(scope, _)| scope.id);
            let mut hold = false;
            if let Some((scope, epoch)) = scheduled {
                let now = std::time::Instant::now();
                let due = match self.rotate_at {
                    Some((s, e, at)) if (s, e) == (scope, epoch) => at,
                    _ => {
                        let task = turn_task(b"rotate", scope, epoch, "");
                        let at = now + self.turn_delay(&task, None);
                        self.rotate_at = Some((scope, epoch, at));
                        at
                    }
                };
                if due > now && !urgent {
                    if !self.defer_wraps {
                        tokio::time::sleep_until(due.into()).await;
                        continue;
                    }
                    // `next_step` returns `Step::Wrap` when the turn comes; that sync rotates.
                    self.rotate_held = true;
                    hold = true;
                }
            } else {
                self.rotate_at = None;
            }

            let states: Vec<_> = (self.scopes.iter())
                .map(|state| (state.scope, state.epoch, state.rotate))
                .collect();
            let mut retry = false;
            for (scope, epoch, rotate) in states {
                if hold && rotate && epoch > 0 && !missing.contains(&scope) {
                    continue;
                }
                if rotate || (epoch == 0 && self.is_owner().await?) {
                    if self.create_protected_epochs
                        && scope.kind == Kind::Channel
                        && matches!(self.dms.get(&scope.id), Some(DmPin::Blocked))
                    {
                        continue;
                    }
                    if self.update_required.contains(&scope) || !self.may_create_epoch(scope) {
                        continue;
                    }
                    if self.own_wrap_refused() {
                        continue;
                    }
                    if !attempted.insert(scope) {
                        retry = true;
                        continue;
                    }
                    let next = epoch.checked_add(1).context("epoch overflow")?;
                    let key = keys::random_key()?;
                    let commitment = self.publish_key(scope, next, &key).await?;
                    // A DM epoch this device starts is new; the other person re-keys
                    // from it if they can't tell.
                    if let (Some(commitment), Some(DmPin::With { anchor, .. })) =
                        (commitment, self.dms.get_mut(&scope.id))
                    {
                        *anchor = Some((next, commitment));
                    }
                    refetch = true;
                }
            }

            self.rotation_retry = retry.then(|| std::time::Instant::now() + backoff(1));
            // This device's own new keys first, so a wrap asked to slow down can't leave
            // the sync without them.
            if refetch {
                continue;
            }
            let mut pending = state.pending;
            if pending.iter().any(|need| need.scope.kind == Kind::Channel) {
                // Learn which channels are DMs before wrapping any channel key.
                match self.learn_dms(&mut catalog).await {
                    Err(error) if after_wraps && let Some(wait) = slow_down(&error) => {
                        self.wrap_later(wait);
                        return Ok(());
                    }
                    learned => learned?,
                }
            }
            // A 429 asked to wait: other syncs leave the wraps to `Step::Wrap` meanwhile.
            let cooling = !connecting
                && (self.wrap_cooldown).is_some_and(|at| at > std::time::Instant::now());
            if cooling {
                pending.clear();
            }
            let me = self.identity.certificate.person_id();
            pending.retain(|need| {
                self.keys
                    .get(&(need.scope, need.epoch))
                    .zip(self.device(&need.device))
                    .is_some_and(|(held, device)| {
                        !held.excluded.contains(&keys::certificate_id(device))
                            && may_wrap(&self.dms, me, need.scope, device.person_id(), held)
                    })
            });
            // Only for needs this device would wrap, so a server can't have it fetch
            // and pin tails for any device it likes.
            let wanted: Vec<_> = pending.iter().map(|need| need.device.clone()).collect();
            match self.fetch_tails(wanted).await {
                Err(error) if let Some(wait) = slow_down(&error) => {
                    self.wrap_later(wait);
                    return Ok(());
                }
                fetched => fetched?,
            }
            let mut refused = Vec::new();
            pending.retain(|need| {
                let Some(device) = self.device(&need.device) else {
                    return false;
                };
                let wrap = !matches!(self.pq_wrap(device), Wrap::Refused);
                if !wrap {
                    refused.push(device.clone());
                }
                wrap
            });
            for device in refused {
                if self
                    .pq_refused
                    .insert(encode(device.signing_key().as_bytes()))
                {
                    self.log_refused(&device);
                }
            }
            // Every online holder sees the same needs: each waits its turn, so one wraps
            // and the others find little or nothing left.
            let pause = if pending.is_empty() || connecting || paused {
                Duration::ZERO
            } else {
                self.wrap_turn(&pending)
            };
            if !pause.is_zero() {
                if self.defer_wraps {
                    // The sync after the pause fetches the needs again.
                    (self.wrap_at).get_or_insert(std::time::Instant::now() + pause);
                    pending.clear();
                } else {
                    tokio::time::sleep(pause).await;
                    match self.pending_needs().await {
                        Err(error) if let Some(wait) = slow_down(&error) => {
                            self.wrap_later(wait);
                            return Ok(());
                        }
                        fresh => {
                            let fresh = fresh?;
                            pending.retain(|need| fresh.contains(need));
                        }
                    }
                }
            }
            // Shuffled so members that wake together start on different devices, and
            // refreshed every 20 wraps to skip needs another member already met.
            pending.shuffle(&mut StdRng::from_seed(*keys::random_key()?));
            while !pending.is_empty() {
                let rest = pending.split_off(pending.len().min(WRAP_BATCH));
                let mut posts = Vec::new();
                for need in pending {
                    let (Some(held), Some(device)) = (
                        self.keys.get(&(need.scope, need.epoch)),
                        self.device(&need.device),
                    ) else {
                        continue;
                    };
                    let me = self.identity.certificate.person_id();
                    if held.excluded.contains(&keys::certificate_id(device)) {
                        continue;
                    }
                    if !may_wrap(&self.dms, me, need.scope, device.person_id(), held) {
                        tracing::warn!(
                            person = %fingerprint(device.person_id()),
                            device = %fingerprint(device.signing_key().as_bytes()),
                            "refused to wrap a DM key: outside the DM, or not made for this pair"
                        );
                        continue;
                    }
                    let key = &held.key;
                    // The epoch's own commitment, which the API checks; a DM's names its pair.
                    let context = EnvelopeContext {
                        server_id: self.server.known_server().server_id,
                        scope: need.scope,
                        epoch: need.epoch,
                        commitment: held.commitment,
                    };
                    let envelope = match self.pq_wrap(device) {
                        Wrap::Hybrid(v3) => context.wrap_hybrid(key, &v3, self.identity)?,
                        Wrap::Classic => context.wrap(key, device, self.identity)?,
                        // Pinned between the check above and here, by another connection.
                        Wrap::Refused => continue,
                    };
                    posts.push((
                        json!({"scope": need.scope, "epoch": need.epoch, "device": need.device, "envelope": encode(&envelope)}),
                        fingerprint(device.person_id()),
                        fingerprint(device.signing_key().as_bytes()),
                    ));
                }
                // Posted a few at a time, multiplexed on one HTTP/2 connection. Asked to
                // slow down, the posts not sent yet stop and the rest waits for a later
                // sync (`Step::Wrap`), so the connection never waits here. Any other
                // failure fails the sync, as when they went one at a time.
                let mut limited = None;
                let mut sent = false;
                {
                    let api = &*self;
                    let stop = &std::sync::atomic::AtomicBool::new(false);
                    let mut replies = futures_util::stream::iter(posts)
                        .map(|(body, person, device)| async move {
                            if stop.load(Ordering::Relaxed) {
                                return Ok((false, None, false));
                            }
                            let reply = (api.request(Method::POST, "/v1/keys").json(&body))
                                .send()
                                .await?;
                            if let Some(super::RateLimited(wait)) =
                                super::RateLimited::from_response(&reply)
                            {
                                stop.store(true, Ordering::Relaxed);
                                return Ok((false, Some(wait), false));
                            }
                            let raced = key_state_raced(reply).await?;
                            if !raced {
                                tracing::info!(%person, %device, "wrapped key for device");
                            }
                            Ok::<_, anyhow::Error>((raced, None, !raced))
                        })
                        .buffer_unordered(WRAP_POSTS);
                    while let Some(reply) = replies.next().await {
                        let (raced, wait, done) = reply?;
                        refetch |= raced;
                        limited = limited.max(wait);
                        sent |= done;
                    }
                }
                if sent {
                    self.wrap_slow_downs = 0;
                }
                if let Some(wait) = limited {
                    self.wrap_later(wait);
                    return Ok(());
                }
                pending = rest;
                if !pending.is_empty() {
                    match self.pending_needs().await {
                        Err(error) if let Some(wait) = slow_down(&error) => {
                            self.wrap_later(wait);
                            return Ok(());
                        }
                        fresh => {
                            let fresh = fresh?;
                            pending.retain(|need| fresh.contains(need));
                        }
                    }
                }
            }
            let changed = self.changes.has_changed()?;
            if !refetch && !changed {
                // Not cut short by a 429: the next one starts its back-off afresh.
                if !cooling {
                    self.wrap_slow_downs = 0;
                }
                return Ok(());
            }
            wrap_race = !changed;
        }
    }

    /// The needs the server lists now: all a refresh between wraps looks at, so it
    /// skips the device list and the checks a full `key_state` makes.
    async fn pending_needs(&self) -> Result<Vec<keys::KeyNeed>> {
        let reply = self.request(Method::GET, "/v1/keys").send().await?;
        let state: KeyState = super::RateLimited::check(reply)?.json().await?;
        Ok(state.pending)
    }

    /// The server asked to slow down mid-wrap: the next `Step::Wrap` wraps the rest,
    /// right away, without the pause. Passes in a row that wrapped nothing wait longer.
    fn wrap_later(&mut self, wait: Duration) {
        self.wrap_slow_downs = self.wrap_slow_downs.saturating_add(1);
        let backoff = Duration::from_secs(1 << (self.wrap_slow_downs - 1).min(6));
        let wait = wait.max(backoff).min(WRAP_SLOW_DOWN_MAX);
        tracing::info!(?wait, "asked to slow down; wrapping the rest later");
        self.wrap_cooldown = Some(std::time::Instant::now() + wait);
    }

    async fn key_state(&mut self) -> Result<KeyState> {
        // Both at once: one round trip instead of two.
        let keys = self.request(Method::GET, "/v1/keys").send();
        let devices = self.request(Method::GET, "/v1/member-devices").send();
        let (state, devices) = tokio::try_join!(
            async {
                let reply = super::RateLimited::check(keys.await?)?;
                Ok::<KeyState, anyhow::Error>(reply.json().await?)
            },
            async { Ok(super::RateLimited::check(devices.await?)?.json().await?) },
        )?;
        for excluded in state
            .scopes
            .iter()
            .map(|s| &s.excluded)
            .chain(state.envelopes.iter().map(|e| &e.excluded))
        {
            ensure!(
                excluded.len() <= super::revocations::MAX_PER_REPLY
                    && excluded
                        .iter()
                        .all(
                            |d| d.split_once('.').is_some_and(|(owner, key)| [owner, key]
                                .iter()
                                .all(|s| s.len() == 43 && decode::<32>(s).is_ok()))
                        ),
                "invalid epoch exclusions"
            );
        }
        self.apply_listed_devices(devices)?;
        // A device that registered between the two replies: list the devices again.
        let unlisted = (state.envelopes.iter().map(|wrapped| &wrapped.sender))
            .chain(state.pending.iter().map(|need| &need.device))
            .any(|device| !self.devices.contains_key(device));
        if unlisted {
            self.sync_devices().await?;
        }
        self.apply_revocations(&state.revocations);
        Ok(state)
    }

    /// Take the listed people's removals. Any member can sign removals for made-up devices,
    /// so a long or unsavable list is cut short instead of failing key sync; this account's
    /// own removals come first, so they are always kept.
    fn apply_revocations(&mut self, listed: &[(String, String)]) {
        let me = self.identity.certificate.person_id();
        let mut people: HashSet<_> = self
            .devices
            .values()
            .map(|cert| *cert.person_id())
            .collect();
        people.extend(self.dms.values().filter_map(|pin| match pin {
            DmPin::With { peer, .. } => Some(*peer),
            DmPin::Blocked => None,
        }));
        people.insert(*me);
        let mut relevant: Vec<_> = listed
            .iter()
            .filter_map(|(person, record)| {
                let Ok(person) = decode::<32>(person) else {
                    tracing::warn!("ignored invalid device revocation owner");
                    return None;
                };
                people.contains(&person).then_some((person, record))
            })
            .collect();
        relevant.sort_by_key(|(person, _)| person != me);
        let limit = super::revocations::MAX_PER_REPLY;
        if relevant.len() > limit {
            tracing::warn!(
                skipped = relevant.len() - limit,
                "too many device revocations; skipped the rest"
            );
            relevant.truncate(limit);
        }
        for (person, record) in relevant {
            let Ok(record) = super::revocations::verify(&person, record) else {
                tracing::warn!("ignored invalid device revocation");
                continue;
            };
            let saved = if &person == me {
                self.revocations.remember_own(&record)
            } else {
                self.revocations.remember(&record)
            };
            let added = match saved {
                Ok(added) => added,
                Err(error) => {
                    tracing::warn!(%error, "could not save device revocation");
                    continue;
                }
            };
            if &person == me {
                self.server.note_revocation(&record);
                self.own_revocations_changed |= added;
            }
        }
    }

    /// Keep a locally issued revocation before contacting any server, so sync can retry it.
    pub async fn revoke_device(&mut self, record: &crate::identity::Revocation) -> Result<()> {
        ensure!(
            record.person_id() == self.identity.certificate.person_id(),
            "wrong revocation owner"
        );
        self.revocations.remember_own(record)?;
        self.own_revocations_changed = true;
        self.server.publish_revocation(&self.session, record).await
    }

    /// The owner's device sync must relay newly observed records to its other servers.
    pub fn take_own_revocations_changed(&mut self) -> bool {
        std::mem::take(&mut self.own_revocations_changed)
    }

    async fn is_owner(&self) -> Result<bool> {
        let me: Value = self
            .request(Method::GET, "/v1/me")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(me["role_ids"]
            .as_array()
            .context("missing roles")?
            .iter()
            .any(|role| role == "owner"))
    }

    fn may_create_epoch(&self, scope: Scope) -> bool {
        self.create_protected_epochs
            || !self.scopes.iter().any(|s| {
                s.scope == scope
                    && (!s.excluded.is_empty()
                        || self
                            .keys
                            .get(&(scope, s.epoch))
                            .is_some_and(|held| !held.excluded.is_empty()))
            })
    }

    /// Start an epoch with this key. Its commitment, or `None` when another epoch or
    /// an access change won the race (or the server refused it).
    async fn publish_key(&self, scope: Scope, epoch: i64, key: &Key) -> Result<Option<[u8; 32]>> {
        let (excluded, revocations) = self.rotation_proposal(scope);
        if self
            .scopes
            .iter()
            .any(|s| s.scope == scope && !s.excluded.is_subset(&excluded))
        {
            tracing::warn!("waiting for authenticated prior epoch exclusions");
            return Ok(None);
        }
        let context = self.epoch_context(scope, epoch, key).excluding(&excluded);
        ensure!(
            !excluded.contains(&keys::certificate_id(&self.identity.certificate)),
            "device excluded from epoch"
        );
        let envelope = self.wrap_for_self(context, key)?;
        let reply = self
            .request(Method::POST, "/v1/keys/epochs")
            .json(&json!({"scope": scope, "epoch": epoch, "commitment": encode(&context.commitment), "envelope": envelope, "excluded": excluded, "revocations": revocations}))
            .send()
            .await?;
        Ok((!key_state_raced(reply).await?).then_some(context.commitment))
    }

    /// A new epoch's context: a pinned DM's commitment names the two people.
    pub(super) fn epoch_context(&self, scope: Scope, epoch: i64, key: &Key) -> EnvelopeContext {
        let server = self.server.known_server().server_id;
        match self.dms.get(&scope.id) {
            Some(DmPin::With { peer, .. }) if scope.kind == Kind::Channel => {
                let me = *self.identity.certificate.person_id();
                EnvelopeContext::new_dm(server, scope, epoch, key, keys::dm_pair(me, *peer))
            }
            _ => EnvelopeContext::new(server, scope, epoch, key),
        }
    }

    /// Which commitment an opened envelope has: `Some(true)` for a DM key made for
    /// the pinned pair, `Some(false)` for a plain one (an ordinary channel's, or a DM
    /// epoch from before pair binding), `None` for neither, as for a DM key made
    /// for another pair or for a DM not pinned yet.
    fn pair_bound(
        &self,
        context: &EnvelopeContext,
        key: &Key,
        excluded: &Excluded,
    ) -> Option<bool> {
        let server = context.server_id;
        let scope = context.scope;
        let epoch = context.epoch;
        if let Some(DmPin::With { peer, .. }) = self.dms.get(&scope.id)
            && scope.kind == Kind::Channel
            && EnvelopeContext::new_dm(
                server,
                scope,
                epoch,
                key,
                keys::dm_pair(*self.identity.certificate.person_id(), *peer),
            )
            .excluding(excluded)
            .commitment
                == context.commitment
        {
            return Some(true);
        }
        (EnvelopeContext::new(server, scope, epoch, key)
            .excluding(excluded)
            .commitment
            == context.commitment)
            .then_some(false)
    }

    pub(super) fn wrap_for_self(&self, context: EnvelopeContext, key: &Key) -> Result<String> {
        let cert = &self.identity.certificate;
        self.revocations
            .check(cert.person_id(), cert.signing_key().as_bytes())?;
        let envelope = match self.pq_wrap(cert) {
            Wrap::Hybrid(v3) => context.wrap_hybrid(key, &v3, self.identity)?,
            Wrap::Classic => context.wrap(key, cert, self.identity)?,
            Wrap::Refused => {
                self.log_refused(cert);
                anyhow::bail!("this server doesn't show this device's post-quantum key");
            }
        };
        tracing::info!(
            person = %fingerprint(cert.person_id()),
            device = %fingerprint(cert.signing_key().as_bytes()),
            "wrapping key for device"
        );
        Ok(encode(&envelope))
    }

    /// Fetch and check the PQ tails of the `wanted` devices whose listed `pq_id` changed
    /// since they were last fetched, `PQ_BATCH` per request, and pin each tail that
    /// verifies against its device's certificate. Only on servers that take hybrid wraps.
    async fn fetch_tails(&mut self, mut wanted: Vec<String>) -> Result<()> {
        if !self.server.hybrid_wraps {
            return Ok(());
        }
        let me = encode(self.identity.certificate.signing_key().as_bytes());
        wanted.sort_unstable();
        wanted.dedup();
        wanted.retain(|id| {
            *id != me
                && (self.pq_ids.get(id))
                    .is_some_and(|pq_id| self.tails.get(id).is_none_or(|tail| tail.0 != *pq_id))
        });
        for batch in wanted.chunks(keys::PQ_BATCH) {
            let request = keys::PqRequest {
                devices: batch.to_vec(),
            };
            let reply = (self
                .request(Method::POST, "/v1/member-devices/pq")
                .json(&request))
            .send()
            .await?;
            let replied: Vec<keys::PqTail> = super::RateLimited::check(reply)?.json().await?;
            let mut found = HashMap::new();
            for tail in replied.iter().filter(|tail| batch.contains(&tail.device)) {
                if !found.contains_key(&tail.device)
                    && let Some(checked) = self.check_tail(tail)
                {
                    found.insert(tail.device.clone(), checked);
                }
            }
            // This account's own devices may pass the pin limit, also before device sync
            // and in bots, so made-up members can't keep them unpinned.
            let me = self.identity.certificate.person_id();
            let (own, others): (Vec<_>, Vec<_>) = (found.values())
                .map(|(hash, v3)| (v3.certificate.signing_key().to_bytes(), *hash, v3))
                .partition(|(_, _, v3)| v3.certificate.person_id() == me);
            let mut differ = HashSet::new();
            for (pins, own) in [(own, true), (others, false)] {
                let pins: Vec<_> = pins
                    .into_iter()
                    .map(|(device, hash, _)| (device, hash))
                    .collect();
                match self.revocations.pin_pq(&pins, own) {
                    Ok(found) => differ.extend(found),
                    // A verified tail stays usable unpinned; `pq_wrap` checks any pin again.
                    Err(error) => tracing::warn!(%error, "couldn't save PQ pins"),
                }
            }
            for id in batch {
                let tail = found
                    .remove(id)
                    .filter(|(_, v3)| !differ.contains(v3.certificate.signing_key().as_bytes()));
                self.tails
                    .insert(id.clone(), (self.pq_ids[id].clone(), tail));
            }
        }
        Ok(())
    }

    /// A fetched tail, if it is the one the directory listed and its device signed it
    /// over the certificate this client verified for that device.
    fn check_tail(&self, tail: &keys::PqTail) -> Option<([u8; 32], PqCertificate)> {
        let device = self.device(&tail.device)?;
        let bytes = decode_bytes(&tail.pq).ok()?;
        let hash: [u8; 32] = Sha256::digest(&bytes).into();
        if self.pq_ids.get(&tail.device) != Some(&encode(&hash[..16])) {
            tracing::warn!(
                device = %fingerprint(device.signing_key().as_bytes()),
                "a PQ key isn't the one listed; ignored"
            );
            return None;
        }
        let v3 = [device.public_bytes().ok()?, &bytes].concat();
        match PqCertificate::verify(*device.person_id(), &v3) {
            Ok(v3) => Some((hash, v3)),
            Err(_) => {
                tracing::warn!(
                    device = %fingerprint(device.signing_key().as_bytes()),
                    "a PQ key didn't verify; ignored"
                );
                None
            }
        }
    }

    /// Hybrid when this server takes hybrid wraps and `device` has a verified tail that
    /// matches its pin, if any. Otherwise classic, unless the device is pinned and this
    /// server takes (or once took) hybrid wraps: then nothing, so a server can't strip a
    /// tail to get a classic wrap. This device is always pinned to its own tail; other
    /// own devices are pinned through device sync.
    fn pq_wrap(&self, device: &DeviceCertificate) -> Wrap {
        let pin = if device.signing_key() == self.identity.certificate.signing_key() {
            Ok(self.own_tail().map(|(hash, _)| hash))
        } else {
            self.revocations.pq_pin(device.signing_key().as_bytes())
        };
        let pin = match pin {
            Ok(pin) => pin,
            Err(error) => {
                tracing::warn!(%error, "couldn't read a PQ pin");
                return Wrap::Refused;
            }
        };
        if self.server.hybrid_wraps
            && let Some((hash, v3)) = self.tail(device)
            && pin.is_none_or(|pin| pin == hash)
        {
            return Wrap::Hybrid(Box::new(v3));
        }
        let server = self.server.known_server().server_id;
        // A store that can't be read counts as having seen hybrid wraps: fail closed.
        let seen = || self.revocations.hybrid_seen(&server).unwrap_or(true);
        if pin.is_some() && (self.server.hybrid_wraps || seen()) {
            Wrap::Refused
        } else {
            Wrap::Classic
        }
    }

    /// `device`'s verified tail, if the directory still lists it for the very certificate
    /// it was checked against. This device's own is rebuilt from its seed, not fetched.
    fn tail(&self, device: &DeviceCertificate) -> Option<([u8; 32], PqCertificate)> {
        let id = encode(device.signing_key().as_bytes());
        let pq_id = self.pq_ids.get(&id)?;
        if device.signing_key() == self.identity.certificate.signing_key() {
            let (hash, v3) = self.own_tail()?;
            return (*pq_id == encode(&hash[..16])).then_some((hash, v3));
        }
        let (fetched, tail) = self.tails.get(&id)?;
        let (hash, v3) = tail.as_ref().filter(|_| fetched == pq_id)?;
        let listed = device.public_bytes().ok()?;
        (v3.certificate.public_bytes().ok() == Some(listed)).then(|| (*hash, v3.clone()))
    }

    /// This device's own tail: its SHA-256 and the v3 certificate.
    fn own_tail(&self) -> Option<([u8; 32], PqCertificate)> {
        let v3 = self.identity.pq_certificate().ok()?;
        let hash = Sha256::digest(&v3[PUBLIC_CERT_LEN..]).into();
        let person = *self.identity.certificate.person_id();
        Some((hash, PqCertificate::verify(person, &v3).ok()?))
    }

    /// Whether this device may not start an epoch here, because the server doesn't show
    /// its own post-quantum key (see `pq_wrap`). Logged once per connection. Automatic
    /// key work skips such an epoch: its scope stays unusable, as `current_key` says,
    /// while the connection and every other scope carry on.
    fn own_wrap_refused(&mut self) -> bool {
        let identity = self.identity;
        let cert = &identity.certificate;
        if !matches!(self.pq_wrap(cert), Wrap::Refused) {
            return false;
        }
        if self
            .pq_refused
            .insert(encode(cert.signing_key().as_bytes()))
        {
            self.log_refused(cert);
        }
        true
    }

    /// Fails closed (#803): the key stays unwrapped for that device, and the log says why.
    fn log_refused(&self, device: &DeviceCertificate) {
        tracing::warn!(
            person = %fingerprint(device.person_id()),
            device = %fingerprint(device.signing_key().as_bytes()),
            "refused to wrap a key: this server doesn't show the device's pinned post-quantum key"
        );
    }

    /// Iterate current verified member-device certificates for fingerprint display.
    pub fn devices(&self) -> impl Iterator<Item = &DeviceCertificate> {
        self.devices
            .values()
            .filter(|cert| self.revocations.allows(cert))
    }

    /// Changes whenever `devices()` may have: the list was synced with a different
    /// result, or a device removal was learned. Lets callers cache what they derive from it.
    pub fn devices_generation(&self) -> u64 {
        self.devices_generation
            .max(REVOKED_AT.load(Ordering::Acquire))
    }

    /// How long to wait before wrapping `pending`. The epoch's creator goes at once; every
    /// other holder waits at least one turn, so it can't tie with the creator.
    fn wrap_turn(&self, pending: &[keys::KeyNeed]) -> Duration {
        let Some(first) =
            (pending.iter()).min_by_key(|need| (&need.device, need.scope.id, need.epoch))
        else {
            return Duration::ZERO;
        };
        let mine = self.identity.certificate.signing_key().to_bytes();
        if (self.keys.get(&(first.scope, first.epoch)))
            .is_some_and(|held| held.sender_device == mine)
        {
            return Duration::ZERO;
        }
        let task = turn_task(b"wrap", first.scope, first.epoch, &first.device);
        TURN_MAX / TURNS + self.turn_delay(&task, Some(&first.device))
    }

    /// This device's place in the turn order for `task`, among the known devices but `skip`.
    fn turn_delay(&self, task: &[u8], skip: Option<&str>) -> Duration {
        let me = encode(self.identity.certificate.signing_key().as_bytes());
        let others = (self.devices.keys())
            .map(String::as_str)
            .filter(|device| Some(*device) != skip);
        turn_delay(task, &me, others)
    }

    pub(super) fn device(&self, id: &str) -> Option<&DeviceCertificate> {
        self.devices
            .get(id)
            .filter(|cert| self.revocations.allows(cert))
    }

    /// Pin a DM channel to the person it is with. `false` when it is pinned to
    /// someone else (the server relabelled it) or blocked: it must not be used.
    pub fn bind_dm(&mut self, channel: [u8; 32], peer: PersonId) -> bool {
        if let Some(pin) = self.dms.get(&channel) {
            return matches!(pin, DmPin::With { peer: bound, .. } if *bound == peer);
        }
        if self.pins_lost {
            self.dms.insert(channel, DmPin::Blocked);
            return false;
        }
        self.dms.insert(channel, DmPin::With { peer, anchor: None });
        let me = *self.identity.certificate.person_id();
        // Keys taken before this channel was known as a DM must pass the checks too.
        self.keys.retain(|(scope, _), held| {
            scope.kind != Kind::Channel
                || scope.id != channel
                || dm_member(&me, &peer, &held.sender)
        });
        let server_id = self.server.known_server().server_id;
        for ((scope, epoch), held) in &mut self.keys {
            if scope.kind == Kind::Channel && scope.id == channel {
                held.pair_bound = EnvelopeContext::new_dm(
                    server_id,
                    *scope,
                    *epoch,
                    &held.key,
                    keys::dm_pair(me, peer),
                )
                .excluding(&held.excluded)
                .commitment
                    == held.commitment;
            }
        }
        true
    }

    /// Whether this server's DM pins couldn't be read or saved, so its DMs are paused.
    pub fn dms_paused(&self) -> bool {
        self.pins_lost
    }

    /// The pins couldn't be saved: pause this server's DMs, as if they were lost.
    pub fn pause_dms(&mut self) {
        self.pins_lost = true;
    }

    /// DM channels pinned so far.
    pub fn dms(&self) -> &HashMap<[u8; 32], DmPin> {
        &self.dms
    }

    /// Whether this DM channel can take a message only the two people can read:
    /// pinned to `peer`, and its current epoch chains to a key this device knows is
    /// new (see `trusted_epoch`), wrapped to it by one of the two.
    pub fn dm_private(&self, channel: &[u8; 32], peer: &PersonId) -> bool {
        let scope = Scope {
            kind: Kind::Channel,
            id: *channel,
        };
        let me = self.identity.certificate.person_id();
        !self.pins_lost
            && matches!(self.dms.get(channel), Some(DmPin::With { peer: bound, .. }) if bound == peer)
            && self.current_key(scope).is_ok_and(|(epoch, _)| {
                self.trusted_epoch(scope) == Some(epoch)
                    && (self.keys.get(&(scope, epoch)))
                        .is_some_and(|held| dm_member(me, peer, &held.sender))
            })
    }

    /// Historical plaintext may leave this server only if its own epoch key was
    /// committed to the pinned pair. A later DM pin cannot relabel ordinary chat.
    pub(super) fn dm_history_epoch(&self, channel: [u8; 32], epoch: i64) -> Option<bool> {
        let scope = Scope {
            kind: Kind::Channel,
            id: channel,
        };
        self.keys.get(&(scope, epoch)).map(|held| held.pair_bound)
    }

    /// The newest DM epoch this device can tell only the two people hold: its anchor
    /// (an epoch it started itself after pinning, or reached before), then each epoch
    /// a key link from one of the two names, sent in the epoch trusted so far.
    fn trusted_epoch(&self, scope: Scope) -> Option<i64> {
        let Some(DmPin::With {
            anchor: Some(anchor),
            ..
        }) = self.dms.get(&scope.id)
        else {
            return None;
        };
        // Only keys made for this pair count; a plain DM epoch from before is not one.
        let commitment = |epoch| {
            (self.keys.get(&(scope, epoch)))
                .filter(|held| held.pair_bound)
                .map(|held| held.commitment)
        };
        let links = self.links.get(&scope.id).map_or(&[][..], Vec::as_slice);
        chain(*anchor, commitment, links)
    }

    /// Move a DM's anchor up to its newest trusted epoch, so it is saved.
    fn advance_anchor(&mut self, scope: Scope) {
        let Some(epoch) = self.trusted_epoch(scope) else {
            return;
        };
        let commitment = self.keys.get(&(scope, epoch)).map(|held| held.commitment);
        if let (Some(commitment), Some(DmPin::With { anchor, .. })) =
            (commitment, self.dms.get_mut(&scope.id))
        {
            *anchor = Some((epoch, commitment));
        }
    }

    /// Note a key link opened in a pinned DM, if one of its two people sent it.
    pub(super) fn note_link(
        &mut self,
        channel: &[u8; 32],
        epoch: i64,
        person: &PersonId,
        link: KeyLink,
    ) {
        let me = self.identity.certificate.person_id();
        if let Some(DmPin::With { peer, .. }) = self.dms.get(channel)
            && dm_member(me, peer, person)
        {
            let links = self.links.entry(*channel).or_default();
            if !links.contains(&(epoch, link)) {
                links.push((epoch, link));
            }
            self.advance_anchor(Scope {
                kind: Kind::Channel,
                id: *channel,
            });
        }
    }

    /// Whether this person may take a live file offered in this channel: in a DM,
    /// only the pinned other person (not even this person's own other devices).
    #[cfg(feature = "voice")]
    pub(super) fn dm_peer_is(&self, channel: &[u8; 32], person: &PersonId) -> bool {
        dm_peer_is(&self.dms, self.pins_lost, channel, person)
    }

    /// Whether this device may accept a live file `offerer` offered in this channel.
    #[cfg(feature = "voice")]
    pub(super) fn may_accept_offer(&self, channel: &[u8; 32], offerer: &PersonId) -> bool {
        let me = self.identity.certificate.person_id();
        may_accept_offer(&self.dms, self.pins_lost, me, channel, offerer)
    }

    /// Whether a key of this scope may come from or go to this person: anyone for
    /// a channel or space, only the two people for a pinned DM. Live files in a DM
    /// follow the same rule.
    pub(super) fn dm_allows(&self, scope: Scope, person: &PersonId) -> bool {
        dm_allows(
            &self.dms,
            self.identity.certificate.person_id(),
            scope,
            person,
        )
    }

    /// For each pinned DM whose current epoch doesn't chain to a trusted one, look
    /// for its key link in history, then re-key: announce a fresh key in a link in
    /// the current epoch and start the next epoch with it, wrapped only to the pair.
    /// An earlier key may have reached others while the channel wasn't known as a
    /// DM. Returns whether key state changed.
    async fn rekey_dms(&mut self) -> Result<bool> {
        let mut changed = false;
        self.rekey_failures = 0;
        let readable: Vec<_> = (self.scopes.iter())
            .filter(|state| state.scope.kind == Kind::Channel && !state.rotate && state.epoch > 0)
            .map(|state| (state.scope, state.epoch))
            .collect();
        // Forget attempts for epochs that moved on, so no deadline stays in the past.
        self.rekeyed.retain(|(channel, epoch), _| {
            readable.contains(&(
                Scope {
                    kind: Kind::Channel,
                    id: *channel,
                },
                *epoch,
            ))
        });
        for (scope, epoch) in readable {
            if !matches!(self.dms.get(&scope.id), Some(DmPin::With { .. })) {
                continue;
            }
            self.advance_anchor(scope);
            let slot = (scope.id, epoch);
            if self.trusted_epoch(scope) == Some(epoch) {
                self.rekeyed.remove(&slot);
                continue;
            }
            let now = std::time::Instant::now();
            if self.rekeyed.get(&slot).is_some_and(|(_, next)| now < *next) {
                continue;
            }
            // Try again later, waiting longer each time, until this epoch is trusted.
            let tries = self.rekeyed.get(&slot).map_or(0, |(tries, _)| *tries) + 1;
            self.rekeyed.insert(slot, (tries, now + backoff(tries)));
            self.scan_links(scope, epoch).await;
            if self.trusted_epoch(scope) == Some(epoch) {
                self.rekeyed.remove(&slot);
                continue;
            }
            // Checked before a link is posted, so none points at an epoch never made.
            if !self.may_create_epoch(scope) || self.own_wrap_refused() {
                continue;
            }
            let current = self.key(scope, epoch).cloned();
            let linked = match recovery(current.is_some(), tries) {
                Recovery::Wait => continue,
                Recovery::Link => true,
                Recovery::Fresh => false,
            };
            let next = epoch.checked_add(1).context("epoch overflow")?;
            let key = keys::random_key()?;
            let context = self
                .epoch_context(scope, next, &key)
                .excluding(&self.rotation_proposal(scope).0);
            if linked && let Some(current) = current {
                let link = KeyLink {
                    epoch: next,
                    commitment: context.commitment,
                };
                let body = MessageBody {
                    key_link: Some(link),
                    ..MessageBody::default()
                };
                let id = *keys::random_key()?;
                if let Err(error) = self
                    .post_at(
                        &scope.id,
                        id,
                        epoch,
                        &current,
                        &body,
                        super::chat::Posting::Plain,
                    )
                    .await
                {
                    tracing::warn!(error = %format_args!("{error:#}"), "announcing a DM key failed");
                    continue;
                }
            }
            // A server without DM re-keying refuses; this DM then stays unused there.
            if let Some(commitment) = self.publish_key(scope, next, &key).await?
                && let Some(DmPin::With { anchor, .. }) = self.dms.get_mut(&scope.id)
            {
                *anchor = Some((next, commitment));
                self.rekeyed.remove(&slot);
            }
            changed = true;
        }
        Ok(changed)
    }

    /// The earliest retry for an untrusted DM epoch or a lost rotation race,
    /// so the connection can sync then even without an event.
    pub fn next_rekey(&self) -> Option<std::time::Instant> {
        self.rekeyed
            .values()
            .map(|(_, next)| *next)
            .chain(self.rotation_retry)
            .min()
    }

    /// A timer-driven sync failed before it could move the due attempts on: push
    /// them back, waiting longer after each failure in a row, so it can't spin.
    pub fn rekey_failed(&mut self) {
        self.rekey_failures += 1;
        if let Some(next) = &mut self.rotation_retry {
            *next = std::time::Instant::now() + backoff(self.rekey_failures);
        }
        delay_due(
            &mut self.rekeyed,
            std::time::Instant::now(),
            self.rekey_failures,
        );
    }

    /// Something is waiting to go out: try untrusted DM epochs on the next sync.
    pub fn rekey_now(&mut self) {
        let now = std::time::Instant::now();
        for (_, next) in self.rekeyed.values_mut() {
            *next = (*next).min(now);
        }
    }

    /// Open the DM's recent history from before `epoch`, which notes its key links.
    // shortcut: four pages back; a link buried deeper means one more re-key.
    async fn scan_links(&mut self, scope: Scope, epoch: i64) {
        let mut before = None;
        for _ in 0..4 {
            let Ok(records) = self.message_page(&scope.id, before.as_ref(), 50).await else {
                return;
            };
            for record in records.iter().filter(|record| record.epoch < epoch) {
                let _ = self.open_message(&scope.id, record).await;
            }
            match records.last() {
                Some(last) if records.len() == 50 => before = Some(last.id),
                _ => return,
            }
        }
    }

    /// Pin the DMs the catalog lists. One pinned to someone else keeps its pin.
    /// `catalog` is the one this sync pass already fetched, if any.
    pub(super) async fn learn_dms(&mut self, catalog: &mut Option<super::Catalog>) -> Result<()> {
        for channel in &self.catalog_once(catalog).await?.channels {
            if channel.kind == "dm"
                && let Some(peer) = channel.peer.as_deref()
                && !self.bind_dm(channel.id, decode(peer)?)
            {
                tracing::warn!("the server relabelled a pinned DM; keeping the pin");
            }
        }
        Ok(())
    }

    /// `catalog`, fetched now unless it already was: one fetch serves a whole sync pass.
    pub(super) async fn catalog_once<'c>(
        &self,
        catalog: &'c mut Option<super::Catalog>,
    ) -> Result<&'c super::Catalog> {
        if catalog.is_none() {
            *catalog = Some(self.catalog().await?);
        }
        Ok(catalog.as_ref().expect("just fetched"))
    }

    pub(super) async fn sync_devices(&mut self) -> Result<()> {
        let reply = self
            .request(Method::GET, "/v1/member-devices")
            .send()
            .await?;
        let listed: Vec<MemberDevice> = super::RateLimited::check(reply)?.json().await?;
        self.apply_listed_devices(listed)
    }

    /// `apply_devices` for a list the server just sent.
    fn apply_listed_devices(&mut self, listed: Vec<MemberDevice>) -> Result<()> {
        self.apply_devices(listed, |person, bytes| {
            #[cfg(test)]
            reconnect_tests::VERIFIES.with(|count| count.set(count.get() + 1));
            DeviceCertificate::verify_public(person, bytes)
        })
    }

    /// Replace the member devices with `listed`, checking only certificates this
    /// session hasn't verified for that same person with the same bytes. Revocations
    /// aren't cached: `devices()` and `device()` check them on every use.
    fn apply_devices(
        &mut self,
        listed: Vec<MemberDevice>,
        mut verify: impl FnMut(PersonId, &[u8]) -> Result<DeviceCertificate, IdentityError>,
    ) -> Result<()> {
        let mut verified = HashMap::new();
        let mut devices = HashMap::new();
        let mut pq_ids = HashMap::new();
        for device in listed {
            let key = (decode(&device.person)?, decode_bytes(&device.certificate)?);
            let certificate = match self.verified.get(&key) {
                Some(certificate) => certificate.clone(),
                None => verify(key.0, &key.1)?,
            };
            verified.insert(key, certificate.clone());
            let id = encode(certificate.signing_key().as_bytes());
            if !self.devices.contains_key(&id) {
                tracing::info!(
                    person = %fingerprint(certificate.person_id()),
                    device = %fingerprint(certificate.signing_key().as_bytes()),
                    "member device added"
                );
            }
            // A later duplicate replaces an earlier one, as in `devices`.
            match device.pq_id {
                Some(pq_id) => pq_ids.insert(id.clone(), pq_id),
                None => pq_ids.remove(&id),
            };
            devices.insert(id, certificate);
        }
        self.pq_ids = pq_ids;
        // Keep tails only for listed devices, and look again for missing ones, which a
        // race may have left out.
        self.tails
            .retain(|id, (_, tail)| tail.is_some() && self.pq_ids.contains_key(id));
        for (id, certificate) in &self.devices {
            if !devices.contains_key(id) {
                if self.create_protected_epochs {
                    if self.former_devices.len() < super::revocations::MAX_PER_REPLY {
                        self.former_devices.insert((
                            *certificate.person_id(),
                            certificate.signing_key().to_bytes(),
                        ));
                    } else {
                        tracing::warn!("former device limit reached");
                    }
                }
                tracing::info!(
                    person = %fingerprint(certificate.person_id()),
                    device = %fingerprint(certificate.signing_key().as_bytes()),
                    "member device removed"
                );
            }
        }
        self.replace_devices(devices);
        self.verified = verified;
        Ok(())
    }

    fn replace_devices(&mut self, devices: HashMap<String, DeviceCertificate>) {
        let same_person = |(id, certificate): (&String, &DeviceCertificate)| {
            self.devices
                .get(id)
                .is_some_and(|known| known.person_id() == certificate.person_id())
        };
        if devices.len() != self.devices.len() || !devices.iter().all(same_person) {
            self.devices_generation = next_devices_generation();
        }
        self.devices = devices;
    }

    /// Await the next event and reconcile key work when needed.
    pub async fn next_event(&mut self) -> Result<Option<Event>> {
        while let Some(update) = self.next_update().await? {
            if let Update::Event(event) = update {
                return Ok(Some(event));
            }
        }
        Ok(None)
    }

    /// Await the next API event, including presence changes.
    pub async fn next_update(&mut self) -> Result<Option<Update>> {
        loop {
            match self.next_step().await? {
                Some(Step::Update(update)) => return Ok(Some(update)),
                Some(Step::Sync) => self.sync_queued().await?,
                Some(Step::Wrap) => {
                    if let Err(error) = self.sync().await {
                        tracing::warn!(error = %format_args!("{error:#}"), "wrapping keys failed");
                    }
                }
                None => return Ok(None),
            }
        }
    }

    /// Like `next_update`, but returns `Step::Sync` instead of syncing, so it is cancel-safe:
    /// a `select!` may drop it at any await without losing a frame or restarting a sync.
    pub async fn next_step(&mut self) -> Result<Option<Step>> {
        loop {
            if self.stale && !self.queued.is_empty() {
                return Ok(Some(Step::Sync));
            }
            if let Some(event) = self.queued.pop_front() {
                return Ok(Some(Step::Update(event)));
            }
            if self.closed {
                return Ok(None);
            }
            let held = (self.rotate_at).filter(|_| self.rotate_held);
            let wrap_at = [self.wrap_at, self.wrap_cooldown, held.map(|(_, _, at)| at)]
                .into_iter()
                .flatten()
                .min();
            let wrap_due = async move {
                match wrap_at {
                    Some(at) => tokio::time::sleep_until(at.into()).await,
                    None => std::future::pending().await,
                }
            };
            // The only await on the stream: a frame is either returned whole or left in it.
            let frame = tokio::select! {
                frame = next_frame(&mut self.events, &mut self.keepalive) => frame?,
                () = wrap_due => return Ok(Some(Step::Wrap)),
            };
            let Some(frame) = frame else {
                return Ok(None);
            };
            self.receive(frame)?;
            // A join queues one notice per missing envelope; one sync covers the whole burst.
            while !self.closed
                && let Some(Some(frame)) = self.events.next().now_or_never()
            {
                self.keepalive.heard();
                self.receive(frame?)?;
            }
        }
    }

    /// The key sync that queued events wait for after `next_step` returned `Step::Sync`.
    pub async fn sync_queued(&mut self) -> Result<()> {
        match self.sync().await {
            Ok(()) => self.stale = false,
            // A queued notice can precede removal of this session. Wait for the close frame.
            Err(error)
                if error
                    .downcast_ref::<reqwest::Error>()
                    .and_then(reqwest::Error::status)
                    == Some(StatusCode::UNAUTHORIZED) =>
            {
                self.queued.clear();
                self.stale = false;
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }

    /// Sync only when the scope's key may be out of date: missing, pending rotation or
    /// removal, behind a key event already received, or due a retry. Saves the round trips
    /// and wrap pause of a full sync when joining a call with the current key.
    #[cfg(feature = "voice")]
    pub(super) async fn sync_unless_fresh(&mut self, scope: Scope) -> Result<()> {
        // Key events already received but not yet returned count too.
        while !self.closed
            && let Some(Some(frame)) = self.events.next().now_or_never()
        {
            self.keepalive.heard();
            // A broken event stream is for the event loop to reconnect; joining goes on
            // over HTTP as before, but key events may be lost, so sync.
            if let Err(error) = frame
                .map_err(anyhow::Error::from)
                .and_then(|frame| self.receive(frame))
            {
                tracing::warn!(error = %format_args!("{error:#}"), "event stream failed while joining voice");
                self.closed = true;
                self.stale = true;
            }
        }
        if !self.key_fresh(scope) {
            self.sync_now().await?;
            // The queued events stay queued; this sync already covered them.
            self.stale = false;
        }
        Ok(())
    }

    #[cfg(feature = "voice")]
    fn key_fresh(&self, scope: Scope) -> bool {
        !self.stale
            // A device removal not synced yet; `current_key` only checks this on newer servers.
            && !self.changes.has_changed().unwrap_or(true)
            && self.current_key(scope).is_ok()
            && self
                .next_rekey()
                .is_none_or(|due| due > std::time::Instant::now())
    }

    fn receive(&mut self, frame: Message) -> Result<()> {
        match frame {
            Message::Text(text) => {
                let update = serde_json::from_str(&text)?;
                if let Update::Event(Event::MemberChanged { person, device, .. }) = &update {
                    let person = fingerprint(&decode(person)?);
                    let device = device
                        .as_deref()
                        .map(decode)
                        .transpose()?
                        .as_ref()
                        .map(fingerprint);
                    tracing::info!(%person, device, "member changed");
                }
                self.stale |= !matches!(
                    &update,
                    Update::Presence(_)
                        | Update::Event(
                            Event::MessageCreated { .. }
                                | Event::MessageDeleted { .. }
                                | Event::VoiceChanged { .. }
                                | Event::LiveFileAccepted { .. }
                        )
                ) && !matches!(&update, Update::Event(event) if event.keeps_access());
                self.queued.push_back(update);
            }
            Message::Close(frame) => {
                self.close_reason = frame.map(|frame| frame.reason.to_string());
                self.closed = true;
            }
            _ => {}
        }
        Ok(())
    }

    /// Set the presence choice the person picked, for all their devices.
    pub async fn set_status(&self, status: Status) -> Result<()> {
        self.request(Method::PUT, "/v1/me/status")
            .json(&json!({"status": status, "picked": true}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Report whether this device has had no input for a while. Older servers don't know
    /// idle devices (404) and keep showing the picked status.
    pub async fn set_idle(&self, idle: bool) -> Result<()> {
        let reply = self
            .request(Method::PUT, "/v1/me/idle")
            .json(&json!({"idle": idle}))
            .send()
            .await?;
        if reply.status() != StatusCode::NOT_FOUND {
            reply.error_for_status()?;
        }
        Ok(())
    }

    /// Leave this member out of others' member lists while they appear offline.
    pub async fn set_hide_offline(&self, hide_offline: bool) -> Result<()> {
        self.request(Method::PUT, "/v1/me/hide-offline")
            .json(&json!({"hide_offline": hide_offline}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Encrypt and replace the server name.
    pub async fn set_server_name(&self, name: &[u8]) -> Result<()> {
        let name_ct = self.encrypt_metadata(Metadata::ServerName, &self.space().id, name)?;
        self.request(Method::PUT, "/v1/space")
            .json(&json!({"name_ct": name_ct}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Encrypt and replace this member’s display name.
    pub async fn set_display_name(&self, name: &[u8]) -> Result<()> {
        let name_ct = self.encrypt_metadata(
            Metadata::DisplayName,
            self.identity.certificate.person_id(),
            name,
        )?;
        self.request(Method::PUT, "/v1/me/profile")
            .json(&json!({"display_name_ct": name_ct}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Encrypt and replace this member's bio; an empty bio clears it.
    pub async fn set_bio(&self, bio: &str) -> Result<()> {
        let bio_ct = if bio.is_empty() {
            None
        } else {
            let me = self.identity.certificate.person_id();
            Some(self.encrypt_metadata(Metadata::Bio, me, bio.as_bytes())?)
        };
        self.request(Method::PUT, "/v1/me/profile")
            .json(&json!({"bio_ct": bio_ct}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Encrypt and replace this member's custom status (#774); `None` clears it. The
    /// plaintext format belongs to the app.
    pub async fn set_custom_status(&self, status: Option<&[u8]>) -> Result<()> {
        let me = self.identity.certificate.person_id();
        let status_ct = status
            .map(|status| self.encrypt_metadata(Metadata::Status, me, status))
            .transpose()?;
        self.request(Method::PUT, "/v1/me/profile")
            .json(&json!({"status_ct": status_ct}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Encrypt and replace the UTC offset others see this member's local time in (#779);
    /// `None` stops showing it. The plaintext format belongs to the app.
    pub async fn set_local_time(&self, offset: Option<&[u8]>) -> Result<()> {
        let me = self.identity.certificate.person_id();
        let local_time_ct = offset
            .map(|offset| self.encrypt_metadata(Metadata::LocalTime, me, offset))
            .transpose()?;
        self.request(Method::PUT, "/v1/me/profile")
            .json(&json!({"local_time_ct": local_time_ct}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Encrypt and replace this member's generated banner settings (#782); `None` goes
    /// back to the default from their key. The plaintext format belongs to the app.
    pub async fn set_banner(&self, banner: Option<&[u8]>) -> Result<()> {
        let me = self.identity.certificate.person_id();
        let banner_ct = banner
            .map(|banner| self.encrypt_metadata(Metadata::Banner, me, banner))
            .transpose()?;
        self.request(Method::PUT, "/v1/me/profile")
            .json(&json!({"banner_ct": banner_ct}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// Who may write in this member's guestbook on this server (#786).
    pub async fn set_guestbook_mode(&self, mode: crate::guestbook::Mode) -> Result<()> {
        self.request(Method::PUT, "/v1/me/profile")
            .json(&json!({"guestbook_mode": mode}))
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    /// The notes in `owner`'s guestbook this member may see, still sealed.
    pub async fn guestbook(&self, owner: &PersonId) -> Result<Vec<crate::guestbook::Note>> {
        let path = format!("/v1/members/{}/guestbook", encode(owner));
        Ok(self
            .request(Method::GET, &path)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    /// Write or replace my note in `owner`'s guestbook. The plaintext format is the app's.
    pub async fn write_guestbook_note(&self, owner: &PersonId, note: &[u8]) -> Result<()> {
        let me = self.identity.certificate.person_id();
        let id = crate::guestbook::note_id(owner, me);
        let note_ct = self.encrypt_metadata(Metadata::GuestbookNote, &id, note)?;
        let server_id = self.server.known_server().server_id;
        let signature =
            crate::guestbook::sign(self.identity, &server_id, owner, &decode_bytes(&note_ct)?)?;
        let path = format!("/v1/members/{}/guestbook", encode(owner));
        let reply = self
            .request(Method::PUT, &path)
            .json(&json!({"note_ct": note_ct, "signature": encode(&signature)}))
            .send()
            .await?;
        guestbook_accepted(reply).await
    }

    /// Open a note listed for `owner`'s guestbook, once its writer's certified, unrevoked
    /// device is shown to have signed it there.
    pub fn open_guestbook_note(
        &self,
        owner: &PersonId,
        note: &crate::guestbook::Note,
    ) -> Result<Vec<u8>> {
        let writer = decode::<32>(&note.writer)?;
        let device = decode::<32>(&note.writer_device)?;
        self.revocations.check(&writer, &device)?;
        let note_ct = decode_bytes(&note.note_ct)?;
        let certificate =
            DeviceCertificate::verify_public(writer, &decode_bytes(&note.certificate)?)?;
        ensure!(
            certificate.signing_key().as_bytes() == &device,
            KeyError::Signature
        );
        let server_id = self.server.known_server().server_id;
        let signature = decode_bytes(&note.signature)?;
        crate::guestbook::verify_certified(
            &certificate,
            &server_id,
            owner,
            &writer,
            &note_ct,
            &signature,
        )?;
        let id = crate::guestbook::note_id(owner, &writer);
        self.decrypt_metadata(Metadata::GuestbookNote, &id, &note.note_ct)
    }

    /// Remove `writer`'s note from `owner`'s guestbook: my own note, any note in my
    /// guestbook, or, with Delete Messages, anyone's.
    pub async fn remove_guestbook_note(&self, owner: &PersonId, writer: &PersonId) -> Result<()> {
        let path = format!("/v1/members/{}/guestbook/{}", encode(owner), encode(writer));
        guestbook_accepted(self.request(Method::DELETE, &path).send().await?).await
    }

    /// Show `writer`'s waiting note in my guestbook: the one with this `signature`, as
    /// listed. If they replaced it since, the server refuses with `409 note_changed`.
    pub async fn approve_guestbook_note(&self, writer: &PersonId, signature: &str) -> Result<()> {
        let path = format!("/v1/me/guestbook/{}/approve", encode(writer));
        let request = self
            .request(Method::POST, &path)
            .json(&json!({"signature": signature}));
        guestbook_accepted(request.send().await?).await
    }

    /// Create a category with an encrypted name.
    pub async fn create_category(&self, name: &[u8]) -> Result<[u8; 32]> {
        let id = *keys::random_key()?;
        let name_ct = self.encrypt_metadata(Metadata::CategoryName, &id, name)?;
        self.request(Method::POST, "/v1/categories")
            .json(&json!({"id": encode(&id), "position": 0, "name_ct": name_ct}))
            .send()
            .await?
            .error_for_status()?;
        Ok(id)
    }

    /// Create a text or voice channel and initialize its first key epoch.
    pub async fn create_channel(
        &mut self,
        category: &[u8; 32],
        kind: &str,
        name: &[u8],
        topic: &[u8],
    ) -> Result<Scope> {
        let id = *keys::random_key()?;
        let scope = Scope {
            kind: Kind::Channel,
            id,
        };
        let name_ct = self.encrypt_metadata(Metadata::ChannelName, &id, name)?;
        let topic_ct = self.encrypt_metadata(Metadata::ChannelTopic, &id, topic)?;
        let key = keys::random_key()?;
        let context = EnvelopeContext::new(self.server.known_server().server_id, scope, 1, &key);
        let envelope = self.wrap_for_self(context, &key)?;
        self.request(Method::POST, "/v1/channels")
            .json(&json!({
                "id": encode(&id), "kind": kind, "category_id": encode(category), "position": 0,
                "name_ct": name_ct, "topic_ct": topic_ct, "commitment": encode(&context.commitment), "envelope": envelope,
            }))
            .send()
            .await?
            .error_for_status()?;
        let me = *self.identity.certificate.person_id();
        self.keys.insert(
            (scope, 1),
            HeldKey {
                key,
                envelope,
                sender: me,
                sender_device: self.identity.certificate.signing_key().to_bytes(),
                commitment: context.commitment,
                excluded: Default::default(),
                pair_bound: false,
            },
        );
        self.scopes.push(ScopeState {
            scope,
            epoch: 1,
            rotate: false,
            excluded: Default::default(),
        });
        if !self.rotations.covered(self.space(), &Excluded::new()) {
            // Classify the new channel with its actual permissions before it can send.
            self.sync().await?;
        }
        Ok(scope)
    }

    /// Create an invite with the current space key and optional name snapshot.
    pub async fn invite(&mut self, uses: u32, ttl_seconds: u32) -> Result<(String, InviteLink)> {
        self.sync_now().await?;
        let (epoch, key) = self.current_space()?;
        let link_key = keys::random_key()?;
        let server = self.server.known_server();
        let space_key_ct = encode(&keys::seal_invite(
            &server.server_id,
            epoch,
            key,
            &link_key,
        )?);
        let metadata: Value = self
            .request(Method::GET, "/v1/space")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let name_ct = metadata["name_ct"]
            .as_str()
            .map(|ct| -> Result<_> {
                let name = self.decrypt_metadata(Metadata::ServerName, &server.server_id, ct)?;
                self.encrypt_metadata(Metadata::ServerName, &server.server_id, &name)
            })
            .transpose()?;
        let invite: Value = self.request(Method::POST, "/v1/invites")
            .json(&json!({"uses": uses, "ttl_seconds": ttl_seconds, "space_key_ct": space_key_ct, "name_ct": name_ct}))
            .send().await?.error_for_status()?.json().await?;
        Ok((
            invite["id"]
                .as_str()
                .context("missing invite id")?
                .to_owned(),
            InviteLink {
                server: server.clone(),
                code: decode(invite["code"].as_str().context("missing invite code")?)?,
                link_key: Some(link_key),
            },
        ))
    }
}

/// Follow key links from a trusted anchor: each step is a link sent in the epoch
/// trusted so far, naming a later epoch whose commitment matches. An anchor whose
/// commitment differs from the key held for it is not trusted at all.
fn chain(
    anchor: (i64, [u8; 32]),
    commitment: impl Fn(i64) -> Option<[u8; 32]>,
    links: &[(i64, KeyLink)],
) -> Option<i64> {
    if commitment(anchor.0) != Some(anchor.1) {
        return None;
    }
    let mut trusted = anchor.0;
    loop {
        let next = (links.iter())
            .filter(|(within, link)| {
                *within == trusted
                    && link.epoch > trusted
                    && commitment(link.epoch) == Some(link.commitment)
            })
            .map(|(_, link)| link.epoch)
            .max();
        match next {
            Some(epoch) => trusted = epoch,
            None => return Some(trusted),
        }
    }
}

fn dm_member(me: &PersonId, peer: &PersonId, person: &PersonId) -> bool {
    person == me || person == peer
}

/// What a device knows about a DM channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DmPin {
    /// With this person. `anchor` is the newest epoch this device knows only the
    /// two people hold, with its commitment: one it started after pinning, or one
    /// reached from there by key links. `None` until then.
    With {
        peer: PersonId,
        anchor: Option<(i64, [u8; 32])>,
    },
    /// Its person is unknown because the saved pins were lost: its keys go to nobody
    /// else and nothing is sent there.
    Blocked,
}

/// Whether this device may wrap a key of this scope for this person's device: a
/// pinned DM's key only for one of the two, only if it was made for them, and only
/// if one of the two wrapped it for this device.
fn may_wrap(
    dms: &HashMap<[u8; 32], DmPin>,
    me: &PersonId,
    scope: Scope,
    person: &PersonId,
    held: &HeldKey,
) -> bool {
    let dm = scope.kind == Kind::Channel && dms.contains_key(&scope.id);
    dm_allows(dms, me, scope, person)
        && (!dm || (held.pair_bound && dm_allows(dms, me, scope, &held.sender)))
}

/// How to recover a DM epoch that doesn't chain to a trusted one.
#[derive(Debug, PartialEq)]
enum Recovery {
    /// Announce the next key in a link sealed with the current one, then start it.
    Link,
    /// Start the next epoch without a link. Only this device trusts it at first,
    /// having made it after pinning; the other person can't, and re-keys from it
    /// with a link this device then trusts.
    Fresh,
    /// The current key may still arrive.
    Wait,
}

/// With the current key, link from it. Without it (say, two new devices that never
/// held the old key), give it one wait for a late envelope, then start fresh.
fn recovery(have_current: bool, tries: u32) -> Recovery {
    match (have_current, tries) {
        (true, _) => Recovery::Link,
        (false, 1) => Recovery::Wait,
        (false, _) => Recovery::Fresh,
    }
}

/// Move every attempt due before the failure backoff to the end of it.
fn delay_due(
    rekeyed: &mut HashMap<([u8; 32], i64), (u32, std::time::Instant)>,
    now: std::time::Instant,
    failures: u32,
) {
    let until = now + backoff(failures);
    for (_, next) in rekeyed.values_mut() {
        *next = (*next).max(until);
    }
}

/// The wait before the next recovery attempt: 15 s, doubling up to 16 min.
fn backoff(tries: u32) -> Duration {
    Duration::from_secs(15 << tries.saturating_sub(1).min(6))
}

/// Whether this person may take a live file in this channel: in a DM, only the
/// pinned other person, and nobody while this server's DMs are paused.
/// Whether this device may accept a live file offered here by `offerer`: in a DM,
/// only from one of the two people, and not while this server's DMs are paused.
#[cfg(any(feature = "voice", test))]
fn may_accept_offer(
    dms: &HashMap<[u8; 32], DmPin>,
    paused: bool,
    me: &PersonId,
    channel: &[u8; 32],
    offerer: &PersonId,
) -> bool {
    let scope = Scope {
        kind: Kind::Channel,
        id: *channel,
    };
    dm_allows(dms, me, scope, offerer) && !(paused && dms.contains_key(channel))
}

#[cfg(any(feature = "voice", test))]
fn dm_peer_is(
    dms: &HashMap<[u8; 32], DmPin>,
    paused: bool,
    channel: &[u8; 32],
    person: &PersonId,
) -> bool {
    match dms.get(channel) {
        Some(DmPin::With { peer, .. }) => !paused && peer == person,
        Some(DmPin::Blocked) => false,
        None => true,
    }
}

fn dm_allows(
    dms: &HashMap<[u8; 32], DmPin>,
    me: &PersonId,
    scope: Scope,
    person: &PersonId,
) -> bool {
    match dms.get(&scope.id) {
        _ if scope.kind != Kind::Channel => true,
        None => true,
        Some(DmPin::With { peer, .. }) => dm_member(me, peer, person),
        Some(DmPin::Blocked) => person == me,
    }
}

/// How long a 429 asked to wait, if `error` is one.
fn slow_down(error: &anyhow::Error) -> Option<Duration> {
    if let Some(super::RateLimited(wait)) = error.downcast_ref() {
        return Some(*wait);
    }
    let status = error.downcast_ref::<reqwest::Error>()?.status()?;
    (status == StatusCode::TOO_MANY_REQUESTS).then_some(Duration::from_secs(1))
}

async fn key_state_raced(reply: Response) -> Result<bool> {
    let Err(error) = reply.error_for_status_ref() else {
        return Ok(false);
    };
    if reply.status() == StatusCode::CONFLICT
        || (reply.status() == StatusCode::FORBIDDEN
            && matches!(
                reply.json::<Value>().await?["error"].as_str(),
                Some("scope_read_denied" | "recipient_read_denied")
            ))
    {
        tracing::info!("key publication raced another key or an access change");
        return Ok(true);
    }
    Err(error.into())
}

/// Decrypt the optional server name carried by a verified invite link.
pub async fn invite_name(server: &Server, link: &InviteLink) -> Result<Option<Vec<u8>>> {
    ensure!(
        server.known_server() == &link.server,
        "invite pins differ from the established server"
    );
    let key = link
        .link_key
        .as_ref()
        .context("invite has no preview key")?;
    let reply: Value = server
        .request(Method::POST, "/v1/invite-preview")
        .json(&json!({"code": encode(&link.code)}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let ct = decode_bytes(
        reply["space_key_ct"]
            .as_str()
            .context("missing invite key data")?,
    )?;
    let (epoch, space) = keys::open_invite(&link.server.server_id, key, &ct)?;
    reply["name_ct"]
        .as_str()
        .map(|ct| {
            let ct = decode_bytes(ct)?;
            ensure!(
                Metadata::ServerName.epoch(&ct)? == epoch,
                "invite metadata epoch differs"
            );
            Ok(Metadata::ServerName.open(
                &link.server.server_id,
                &link.server.server_id,
                &space,
                &ct,
            )?)
        })
        .transpose()
}

/// The next frame, pinging the server when the socket has been quiet for `PING_AFTER`.
/// Servers answer pings on their own (tungstenite queues the pong), so older ones need no change.
/// Cancel-safe: the deadlines live in `alive`, so dropping and recreating this future keeps them.
async fn next_frame<S>(events: &mut S, alive: &mut Keepalive) -> Result<Option<Message>>
where
    S: Stream<Item = tokio_tungstenite::tungstenite::Result<Message>>
        + Sink<Message, Error = tokio_tungstenite::tungstenite::Error>
        + Unpin,
{
    let pong_by = match alive.ping_sent {
        Some(sent) => sent + PONG_WAIT,
        None => {
            let ping_at = alive.last_frame + PING_AFTER;
            if let Ok(frame) = tokio::time::timeout_at(ping_at, events.next()).await {
                alive.heard();
                return Ok(frame.transpose()?);
            }
            // From now, not from `ping_at`: after sleep or a busy loop the server still gets
            // the full wait to answer.
            let now = tokio::time::Instant::now();
            alive.ping_sent = Some(now);
            now + PONG_WAIT
        }
    };
    let answer = async {
        if !alive.ping_queued {
            // `feed` queues the frame in one poll or not at all, so a cancel can't lose half.
            events.feed(Message::Ping(Default::default())).await?;
            alive.ping_queued = true;
        }
        events.flush().await?;
        anyhow::Ok(events.next().await)
    };
    let frame = tokio::time::timeout_at(pong_by, answer)
        .await
        .context("event stream stopped answering pings")??;
    alive.heard();
    Ok(frame.transpose()?)
}

/// Ok if the server took a guestbook change, or a `guestbook::Refused` with its code.
async fn guestbook_accepted(reply: Response) -> Result<()> {
    let status = reply.status();
    if status.is_success() {
        return Ok(());
    }
    let body: Value = reply.json().await.unwrap_or_default();
    let code = body["error"].as_str().unwrap_or_default().to_owned();
    Err(crate::guestbook::Refused {
        status: status.as_u16(),
        code,
    }
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::DeviceIdentity;
    use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};

    #[test]
    fn exactly_one_device_takes_each_key_task_first() {
        let devices: Vec<String> = (0..40).map(|n| format!("device-{n}")).collect();
        let delays = |devices: &[String], task: &[u8]| -> Vec<Duration> {
            (devices.iter())
                .map(|me| turn_delay(task, me, devices.iter().map(String::as_str)))
                .collect()
        };
        let scope = Scope {
            kind: Kind::Channel,
            id: [7; 32],
        };
        let task = turn_task(b"rotate", scope, 3, "");
        let rotate = delays(&devices, &task);
        assert_eq!(rotate.iter().filter(|d| d.is_zero()).count(), 1);
        assert_eq!(rotate, delays(&devices, &task));
        // Every device gets its own turn inside the window: when the first 12 in line
        // are offline, the next ones still go one after another, not all at once.
        let mut sorted = rotate.clone();
        sorted.sort();
        assert!(sorted[39] < TURN_MAX);
        let online = &sorted[12..];
        assert!(online.windows(2).all(|w| w[1] - w[0] >= TURN_MAX / 40));
        // A small group takes 250 ms turns.
        let mut small = delays(&devices[..4], &task);
        small.sort();
        assert_eq!(small, [0, 250, 500, 750].map(Duration::from_millis));
        // Another epoch or task picks another order, so no device always goes first.
        let firsts: HashSet<_> = (1..20)
            .map(|epoch| {
                let order = delays(&devices, &turn_task(b"wrap", scope, epoch, "device-0"));
                order.iter().position(Duration::is_zero)
            })
            .collect();
        assert!(firsts.len() > 1);
    }

    async fn socket_pair() -> (
        WebSocketStream<tokio::io::DuplexStream>,
        WebSocketStream<tokio::io::DuplexStream>,
    ) {
        let (client, server) = tokio::io::duplex(4096);
        (
            WebSocketStream::from_raw_socket(client, Role::Client, None).await,
            WebSocketStream::from_raw_socket(server, Role::Server, None).await,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn a_quiet_socket_is_pinged_and_the_answer_keeps_it_open() {
        let (mut client, mut server) = socket_pair().await;
        // Reading is enough for the server to answer pings, as axum does.
        tokio::spawn(async move { while server.next().await.is_some() {} });
        let started = tokio::time::Instant::now();
        let mut alive = Keepalive::new();
        let frame = next_frame(&mut client, &mut alive).await.unwrap();
        assert!(matches!(frame, Some(Message::Pong(_))), "{frame:?}");
        assert!(started.elapsed() >= PING_AFTER);
        assert!(alive.ping_sent.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_half_open_socket_fails_after_the_ping_goes_unanswered() {
        let (mut client, _server) = socket_pair().await;
        let started = tokio::time::Instant::now();
        let error = next_frame(&mut client, &mut Keepalive::new())
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("stopped answering"),
            "{error:#}"
        );
        assert!(started.elapsed() >= PING_AFTER + PONG_WAIT);
    }

    /// Reads with the future dropped and recreated every 2 s, as `serve`'s `select!` does
    /// during a call, until one read finishes.
    async fn read_through_ticks(
        client: &mut WebSocketStream<tokio::io::DuplexStream>,
        alive: &mut Keepalive,
    ) -> Result<Option<Message>> {
        let started = tokio::time::Instant::now();
        loop {
            if let Ok(frame) =
                tokio::time::timeout(Duration::from_secs(2), next_frame(client, alive)).await
            {
                return frame;
            }
            assert!(
                started.elapsed() < Duration::from_secs(120),
                "never finished"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_ping_goes_out_on_time_although_the_read_is_recreated_every_tick() {
        let (mut client, mut server) = socket_pair().await;
        let (pinged, mut ping) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(Ok(frame)) = server.next().await {
                if matches!(frame, Message::Ping(_)) {
                    let _ = pinged.send(tokio::time::Instant::now());
                }
            }
        });
        let started = tokio::time::Instant::now();
        let mut alive = Keepalive::new();
        let frame = read_through_ticks(&mut client, &mut alive).await.unwrap();
        assert!(matches!(frame, Some(Message::Pong(_))), "{frame:?}");
        let sent = ping.recv().await.unwrap() - started;
        assert!(
            (PING_AFTER..PING_AFTER + Duration::from_secs(1)).contains(&sent),
            "{sent:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_missing_pong_closes_although_the_read_is_recreated_every_tick() {
        let (mut client, _server) = socket_pair().await;
        let started = tokio::time::Instant::now();
        let error = read_through_ticks(&mut client, &mut Keepalive::new())
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("stopped answering"),
            "{error:#}"
        );
        let waited = started.elapsed();
        assert!(
            (PING_AFTER + PONG_WAIT..PING_AFTER + PONG_WAIT + Duration::from_secs(1))
                .contains(&waited),
            "{waited:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn any_frame_moves_the_ping_deadline() {
        let (mut client, mut server) = socket_pair().await;
        let mut alive = Keepalive::new();
        let started = tokio::time::Instant::now();
        // A dropped read 15 s in keeps the deadline; a frame then restarts it.
        assert!(
            tokio::time::timeout(Duration::from_secs(15), next_frame(&mut client, &mut alive))
                .await
                .is_err()
        );
        server.send(Message::Text("{}".into())).await.unwrap();
        let frame = next_frame(&mut client, &mut alive).await.unwrap();
        assert!(matches!(frame, Some(Message::Text(_))), "{frame:?}");
        tokio::spawn(async move { while server.next().await.is_some() {} });
        let frame = read_through_ticks(&mut client, &mut alive).await.unwrap();
        assert!(matches!(frame, Some(Message::Pong(_))), "{frame:?}");
        assert!(started.elapsed() >= Duration::from_secs(15) + PING_AFTER);
    }

    #[tokio::test]
    async fn profile_and_listing_notices_skip_the_key_sync() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let server = Server::for_test(2, profile.path());
        let (_, identity) = DeviceIdentity::create("reader")?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let socket = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
        let events = EventStream::from_raw_socket(
            tokio_tungstenite::MaybeTlsStream::Plain(crate::route::RouteStream::Direct(socket)),
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let session = Session {
            token: String::new(),
            expires_at: 0,
        };
        let mut client = KeyClient::from_stream(&server, &identity, &session, None, events)?;
        let person = encode(&[1; 32]);
        let light = [
            json!({"type": "member_changed", "person": person, "device": null, "profile": {
                "display_name_ct": "ct", "avatar_hash": null, "bio_ct": null,
                "hide_offline": false, "avatar_initialized": true, "voice_muted": false}}),
            json!({"type": "channel_changed", "part": "channels"}),
        ];
        for notice in light {
            client.receive(Message::Text(notice.to_string().into()))?;
            assert!(!client.stale, "{notice}");
        }
        client.receive(Message::Text(
            json!({"type": "member_changed", "person": person, "device": null})
                .to_string()
                .into(),
        ))?;
        assert!(client.stale);
        assert_eq!(client.queued.len(), 3);
        Ok(())
    }

    #[tokio::test]
    async fn protocol_two_keeps_the_current_key_after_learning_a_removal() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let server = Server::for_test(2, profile.path());
        let (words, identity) = DeviceIdentity::create("reader")?;
        let sibling = DeviceIdentity::add_device(&words, "removed")?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let socket = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
        let events = EventStream::from_raw_socket(
            tokio_tungstenite::MaybeTlsStream::Plain(crate::route::RouteStream::Direct(socket)),
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let session = Session {
            token: String::new(),
            expires_at: 0,
        };
        let mut client = KeyClient::from_stream(&server, &identity, &session, None, events)?;
        let scope = client.space();
        let key = keys::random_key()?;
        let epoch = 7;
        let context = EnvelopeContext::new(server.known_server().server_id, scope, epoch, &key);
        client.keys.insert(
            (scope, epoch),
            HeldKey {
                key: key.clone(),
                envelope: encode(&context.wrap(&key, &identity.certificate, &identity)?),
                sender: *identity.certificate.person_id(),
                sender_device: identity.certificate.signing_key().to_bytes(),
                commitment: context.commitment,
                excluded: Excluded::new(),
                pair_bound: false,
            },
        );
        client.scopes.push(ScopeState {
            scope,
            epoch,
            rotate: false,
            excluded: Excluded::new(),
        });
        client.checked_removals = true;
        assert_eq!(client.current_key(scope)?, (epoch, &key));

        let owner = identity.certificate.person_id();
        let removal = crate::identity::revoke_device(
            &words,
            owner,
            sibling.certificate.signing_key().to_bytes(),
        )?;
        assert!(
            client
                .revocations
                .observe(owner, &encode(&removal.to_bytes()))?
        );
        assert!(client.changes.has_changed()?);
        assert_eq!(client.current_key(scope)?, (epoch, &key));
        Ok(())
    }

    #[cfg(feature = "voice")]
    #[tokio::test]
    async fn joining_voice_syncs_only_when_the_key_may_be_out_of_date() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let server = Server::for_test(3, profile.path());
        let (_, identity) = DeviceIdentity::create("reader")?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let socket = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
        let events = EventStream::from_raw_socket(
            tokio_tungstenite::MaybeTlsStream::Plain(crate::route::RouteStream::Direct(socket)),
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let session = Session {
            token: String::new(),
            expires_at: 0,
        };
        let mut client = KeyClient::from_stream(&server, &identity, &session, None, events)?;
        let scope = Scope {
            kind: Kind::Channel,
            id: [5; 32],
        };
        assert!(!client.key_fresh(scope), "no key yet");

        let (key, epoch) = (keys::random_key()?, 2);
        let context = EnvelopeContext::new(server.known_server().server_id, scope, epoch, &key);
        client.keys.insert(
            (scope, epoch),
            HeldKey {
                key: key.clone(),
                envelope: encode(&context.wrap(&key, &identity.certificate, &identity)?),
                sender: *identity.certificate.person_id(),
                sender_device: identity.certificate.signing_key().to_bytes(),
                commitment: context.commitment,
                excluded: Excluded::new(),
                pair_bound: false,
            },
        );
        client.scopes.push(ScopeState {
            scope,
            epoch,
            rotate: false,
            excluded: Excluded::new(),
        });
        client.checked_removals = true;
        assert!(client.key_fresh(scope));

        // Chat and presence don't touch keys; a key event does.
        let chat = Update::Event(Event::VoiceChanged {
            channel: encode(&[5; 32]),
            people: None,
            unknown: None,
        });
        client.receive(Message::Text(serde_json::to_string(&chat)?.into()))?;
        assert!(client.key_fresh(scope));
        let rotate = Update::Event(Event::RotateNeeded { scope });
        client.receive(Message::Text(serde_json::to_string(&rotate)?.into()))?;
        assert!(!client.key_fresh(scope), "key event not synced yet");
        client.stale = false;

        client.scopes[0].rotate = true;
        assert!(!client.key_fresh(scope), "rotation pending");
        client.scopes[0].rotate = false;

        client.rotation_retry = Some(std::time::Instant::now());
        assert!(!client.key_fresh(scope), "lost rotation race due a retry");
        client.rotation_retry = None;
        assert!(client.key_fresh(scope));

        // Another connection learned of a device removal.
        let (removed, changes) = tokio::sync::watch::channel(());
        client.changes = changes;
        removed.send_replace(());
        assert!(!client.key_fresh(scope), "device removal not synced yet");
        client.changes.borrow_and_update();
        assert!(client.key_fresh(scope));
        Ok(())
    }

    #[cfg(feature = "voice")]
    #[tokio::test]
    async fn a_call_rebuilds_its_name_keys_only_when_the_channel_keys_change() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let server = Server::for_test(3, profile.path());
        let (_, identity) = DeviceIdentity::create("reader")?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let socket = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
        let events = EventStream::from_raw_socket(
            tokio_tungstenite::MaybeTlsStream::Plain(crate::route::RouteStream::Direct(socket)),
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let session = Session {
            token: String::new(),
            expires_at: 0,
        };
        let mut client = KeyClient::from_stream(&server, &identity, &session, None, events)?;
        let channel = [5; 32];
        let scope = Scope {
            kind: Kind::Channel,
            id: channel,
        };
        let hold = |client: &mut KeyClient<'_>, epoch: i64| -> Result<()> {
            let key = keys::random_key()?;
            let context = EnvelopeContext::new(server.known_server().server_id, scope, epoch, &key);
            client.keys.insert(
                (scope, epoch),
                HeldKey {
                    key: key.clone(),
                    envelope: encode(&context.wrap(&key, &identity.certificate, &identity)?),
                    sender: *identity.certificate.person_id(),
                    sender_device: identity.certificate.signing_key().to_bytes(),
                    commitment: context.commitment,
                    excluded: Excluded::new(),
                    pair_bound: false,
                },
            );
            Ok(())
        };
        hold(&mut client, 2)?;
        hold(&mut client, 1)?;
        let held = client.held_keys(&channel);
        assert_eq!(held.iter().map(|(e, _)| *e).collect::<Vec<_>>(), [1, 2]);

        // Chat and presence leave the keys alone, so `sync_key` skips the rebuild.
        let chat = Update::Event(Event::VoiceChanged {
            channel: encode(&channel),
            people: None,
            unknown: None,
        });
        client.receive(Message::Text(serde_json::to_string(&chat)?.into()))?;
        assert_eq!(client.held_keys(&channel), held);

        // A new epoch, or a different key for one, does trigger it.
        hold(&mut client, 3)?;
        let rotated = client.held_keys(&channel);
        assert_ne!(rotated, held);
        hold(&mut client, 3)?;
        assert_ne!(client.held_keys(&channel), rotated);
        Ok(())
    }

    #[tokio::test]
    async fn devices_generation_changes_only_with_the_device_list() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let server = Server::for_test(3, profile.path());
        let (words, identity) = DeviceIdentity::create("reader")?;
        let sibling = DeviceIdentity::add_device(&words, "sibling")?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let socket = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
        let events = EventStream::from_raw_socket(
            tokio_tungstenite::MaybeTlsStream::Plain(crate::route::RouteStream::Direct(socket)),
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let session = Session {
            token: String::new(),
            expires_at: 0,
        };
        let mut client = KeyClient::from_stream(&server, &identity, &session, None, events)?;
        let listed = |certificates: &[&DeviceCertificate]| {
            certificates
                .iter()
                .map(|c| (encode(c.signing_key().as_bytes()), (*c).clone()))
                .collect::<HashMap<_, _>>()
        };
        let mine = listed(&[&identity.certificate]);
        client.replace_devices(mine.clone());
        let start = client.devices_generation();
        client.replace_devices(mine);
        assert_eq!(client.devices_generation(), start, "same list");

        let both = listed(&[&identity.certificate, &sibling.certificate]);
        client.replace_devices(both.clone());
        let added = client.devices_generation();
        assert_ne!(added, start, "device added");
        client.replace_devices(both);
        assert_eq!(client.devices_generation(), added);

        let owner = identity.certificate.person_id();
        let removal = crate::identity::revoke_device(
            &words,
            owner,
            sibling.certificate.signing_key().to_bytes(),
        )?;
        assert!(
            client
                .revocations
                .observe(owner, &encode(&removal.to_bytes()))?
        );
        assert_ne!(client.devices_generation(), added, "device removed");
        assert_eq!(client.devices().count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn an_inline_record_is_checked_like_a_fetched_one() -> Result<()> {
        use crate::messages::{MessageContext, MessageRecord};
        let profile = tempfile::tempdir()?;
        let server = Server::for_test(2, profile.path());
        let (_, identity) = DeviceIdentity::create("sender")?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let socket = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
        let events = EventStream::from_raw_socket(
            tokio_tungstenite::MaybeTlsStream::Plain(crate::route::RouteStream::Direct(socket)),
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let session = Session {
            token: String::new(),
            expires_at: 0,
        };
        let mut client = KeyClient::from_stream(&server, &identity, &session, None, events)?;
        let channel = [9; 32];
        let scope = Scope {
            kind: Kind::Channel,
            id: channel,
        };
        let (key, epoch) = (keys::random_key()?, 1);
        let server_id = server.known_server().server_id;
        let wrap = EnvelopeContext::new(server_id, scope, epoch, &key);
        client.keys.insert(
            (scope, epoch),
            HeldKey {
                key: key.clone(),
                envelope: encode(&wrap.wrap(&key, &identity.certificate, &identity)?),
                sender: *identity.certificate.person_id(),
                sender_device: identity.certificate.signing_key().to_bytes(),
                commitment: wrap.commitment,
                excluded: Excluded::new(),
                pair_bound: false,
            },
        );
        // The sender's certificate is known, so opening needs no request.
        let sender_device = identity.certificate.signing_key().to_bytes();
        let (person, id) = (*identity.certificate.person_id(), [5; 32]);
        client
            .devices
            .insert(encode(&sender_device), identity.certificate.clone());
        let body = MessageBody {
            text: "hello".into(),
            ..Default::default()
        };
        let context = MessageContext {
            server_id,
            channel_id: channel,
            epoch,
            id,
            sender_device,
            person,
        };
        let sealed = context.seal(&key, &identity, &body)?;
        let record = MessageRecord {
            backfilled: false,
            id,
            epoch,
            person,
            sender_device,
            at: 0,
            size: sealed.len(),
            envelope: encode(&sealed),
        };

        // A record under another ID than the event announced is refused.
        let other = Some(Box::new(record.clone()));
        assert!(client.created(&channel, &[6; 32], other).await.is_err());
        // Tampered ciphertext fails the same signature check as a fetched record.
        let mut flipped = sealed.clone();
        *flipped.last_mut().unwrap() ^= 1;
        let tampered = Box::new(MessageRecord {
            envelope: encode(&flipped),
            ..record.clone()
        });
        let inline = client.created(&channel, &id, Some(tampered)).await?;
        assert!(client.open_message(&channel, &inline).await.is_err());
        // The genuine record still opens: the tampered one left nothing cached.
        let inline = client
            .created(&channel, &id, Some(Box::new(record)))
            .await?;
        assert_eq!(client.open_message(&channel, &inline).await?.text, "hello");
        Ok(())
    }

    #[test]
    fn recovery_waits_once_for_a_missing_key_then_starts_fresh() {
        assert_eq!(backoff(1), Duration::from_secs(15));
        assert_eq!(backoff(2), Duration::from_secs(30));
        assert_eq!(backoff(99), Duration::from_secs(960));
        assert_eq!(recovery(true, 1), Recovery::Link);
        assert_eq!(recovery(true, 5), Recovery::Link);
        // Two new devices that never got the old key: wait one round, then re-key
        // without a link rather than never.
        assert_eq!(recovery(false, 1), Recovery::Wait);
        assert_eq!(recovery(false, 2), Recovery::Fresh);
    }

    #[test]
    fn failed_timer_syncs_wait_longer_each_time() {
        let now = std::time::Instant::now();
        let slot = ([9; 32], 3);
        let mut rekeyed = HashMap::from([(slot, (1, now))]);
        // A deadline already passed and the sync fails at once, twice in a row.
        delay_due(&mut rekeyed, now, 1);
        assert_eq!(rekeyed[&slot].1, now + Duration::from_secs(15));
        delay_due(&mut rekeyed, now, 2);
        assert_eq!(rekeyed[&slot].1, now + Duration::from_secs(30));
        // A later deadline stays as it is.
        let later = now + Duration::from_secs(600);
        rekeyed.insert(slot, (4, later));
        delay_due(&mut rekeyed, now, 1);
        assert_eq!(rekeyed[&slot].1, later);
    }

    #[test]
    fn a_paused_device_accepts_no_dm_offer() {
        let (me, peer, other) = ([1; 32], [2; 32], [3; 32]);
        let dms = HashMap::from([([9; 32], DmPin::With { peer, anchor: None })]);
        assert!(may_accept_offer(&dms, false, &me, &[9; 32], &peer));
        assert!(!may_accept_offer(&dms, false, &me, &[9; 32], &other));
        assert!(!may_accept_offer(&dms, true, &me, &[9; 32], &peer));
        // An ordinary channel's offers are unaffected.
        assert!(may_accept_offer(&dms, true, &me, &[8; 32], &other));
    }

    #[test]
    fn a_dm_live_file_goes_only_to_the_pinned_peer_and_not_while_paused() {
        let (me, peer, other) = ([1; 32], [2; 32], [3; 32]);
        let dms = HashMap::from([
            ([9; 32], DmPin::With { peer, anchor: None }),
            ([7; 32], DmPin::Blocked),
        ]);
        assert!(dm_peer_is(&dms, false, &[9; 32], &peer));
        assert!(!dm_peer_is(&dms, false, &[9; 32], &me));
        assert!(!dm_peer_is(&dms, false, &[9; 32], &other));
        // Pins couldn't be saved: outstanding offers stop too.
        assert!(!dm_peer_is(&dms, true, &[9; 32], &peer));
        assert!(!dm_peer_is(&dms, false, &[7; 32], &peer));
        // An ordinary channel is anyone's.
        assert!(dm_peer_is(&dms, true, &[8; 32], &other));
    }

    #[test]
    fn two_devices_with_conflicting_pins_dont_leak_the_key() {
        // Alice's two devices; the server told device 2 the DM is with Carol.
        let (words, first) = DeviceIdentity::create("first").unwrap();
        let second = DeviceIdentity::add_device(&words, "second").unwrap();
        let alice = *first.certificate.person_id();
        let (bob, carol) = ([2; 32], [3; 32]);
        let scope = Scope {
            kind: Kind::Channel,
            id: [9; 32],
        };
        // Device 1 starts an epoch for Alice and Bob and wraps it to device 2.
        let key = keys::random_key().unwrap();
        let made = EnvelopeContext::new_dm([1; 32], scope, 3, &key, keys::dm_pair(alice, bob));
        let envelope = made.wrap(&key, &second.certificate, &first).unwrap();
        let opened = made.open(&second, &first.certificate, &envelope).unwrap();
        // Device 2 can tell it isn't a key for Alice and Carol, nor a plain one, so
        // it doesn't keep it.
        assert!(!made.commits_dm(&opened, keys::dm_pair(alice, carol)));
        assert!(!made.commits(&opened));
        assert!(made.commits_dm(&opened, keys::dm_pair(bob, alice)));
        // Nor does it wrap a DM key that wasn't made for its pinned pair, even to
        // the person its pin names, or a pair key to anyone else.
        let dms = HashMap::from([(
            scope.id,
            DmPin::With {
                peer: carol,
                anchor: None,
            },
        )]);
        let held = |sender, pair_bound| HeldKey {
            key: key.clone(),
            envelope: String::new(),
            sender,
            sender_device: [0; 32],
            commitment: made.commitment,
            excluded: Excluded::new(),
            pair_bound,
        };
        assert!(!may_wrap(&dms, &alice, scope, &carol, &held(alice, false)));
        assert!(may_wrap(&dms, &alice, scope, &carol, &held(alice, true)));
        assert!(may_wrap(&dms, &alice, scope, &carol, &held(carol, true)));
        assert!(!may_wrap(&dms, &alice, scope, &bob, &held(alice, true)));
        // Nor a pair key that someone outside the pair wrapped for this device.
        assert!(!may_wrap(&dms, &alice, scope, &carol, &held(bob, true)));
        assert!(!may_wrap(&dms, &alice, scope, &alice, &held(bob, true)));
        // Ordinary channels are unchanged.
        let channel = Scope {
            id: [8; 32],
            ..scope
        };
        assert!(may_wrap(&dms, &alice, channel, &bob, &held(carol, false)));
    }

    #[test]
    fn only_epochs_linked_from_a_new_key_are_trusted() {
        let link = |epoch, commitment| KeyLink { epoch, commitment };
        // Epoch 3 is the key this device started after pinning; 4 and 5 were shared
        // before the pin by someone else, 6 was announced in 3 by the other person.
        let held = |epoch: i64| (3..=6).contains(&epoch).then_some([epoch as u8; 32]);
        assert_eq!(chain((3, [3; 32]), held, &[]), Some(3));
        let links = [
            // A link sent in an epoch that isn't trusted proves nothing.
            (4, link(5, [5; 32])),
            // Nor does one whose commitment isn't that epoch's.
            (3, link(5, [9; 32])),
            (3, link(6, [6; 32])),
        ];
        assert_eq!(chain((3, [3; 32]), held, &links), Some(6));
        // A higher epoch number alone is not enough, and a changed anchor key is nothing.
        assert_eq!(chain((3, [3; 32]), held, &links[..2]), Some(3));
        assert_eq!(chain((3, [7; 32]), held, &links), None);
    }

    #[test]
    fn a_dm_key_only_comes_from_and_goes_to_the_two_people() {
        let (me, peer, mallory) = ([1; 32], [2; 32], [3; 32]);
        let dm = Scope {
            kind: Kind::Channel,
            id: [9; 32],
        };
        let channel = Scope { id: [8; 32], ..dm };
        let space = Scope {
            kind: Kind::Space,
            id: [9; 32],
        };
        let blocked = Scope { id: [7; 32], ..dm };
        let dms = HashMap::from([
            (dm.id, DmPin::With { peer, anchor: None }),
            (blocked.id, DmPin::Blocked),
        ]);
        assert!(dm_allows(&dms, &me, dm, &me) && dm_allows(&dms, &me, dm, &peer));
        assert!(!dm_allows(&dms, &me, dm, &mallory));
        // A DM whose pin was lost keeps its keys to this person's own devices.
        assert!(dm_allows(&dms, &me, blocked, &me));
        assert!(!dm_allows(&dms, &me, blocked, &peer));
        // Channels and the space follow the server's membership, as before.
        assert!(dm_allows(&dms, &me, channel, &mallory));
        assert!(dm_allows(&dms, &me, space, &mallory));
    }

    async fn test_client<'a>(
        server: &'a Server,
        identity: &'a DeviceIdentity,
    ) -> Result<KeyClient<'a>> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let socket = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
        let events = EventStream::from_raw_socket(
            tokio_tungstenite::MaybeTlsStream::Plain(crate::route::RouteStream::Direct(socket)),
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await;
        let session = Session {
            token: String::new(),
            expires_at: 0,
        };
        KeyClient::from_stream(server, identity, &session, None, events)
    }

    fn listed(person: &PersonId, certificate: &[u8]) -> MemberDevice {
        MemberDevice {
            person: encode(person),
            certificate: encode(certificate),
            pq_id: None,
        }
    }

    /// Verify like the real sync, counting each signature check.
    fn counting(
        calls: &std::cell::Cell<u32>,
    ) -> impl FnMut(PersonId, &[u8]) -> Result<DeviceCertificate, IdentityError> + '_ {
        |person, bytes| {
            calls.set(calls.get() + 1);
            DeviceCertificate::verify_public(person, bytes)
        }
    }

    #[tokio::test]
    async fn an_unchanged_device_certificate_is_verified_once() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let server = Server::for_test(2, profile.path());
        let (words, identity) = DeviceIdentity::create("reader")?;
        let sibling = DeviceIdentity::add_device(&words, "sibling")?;
        let mut client = test_client(&server, &identity).await?;
        let person = *identity.certificate.person_id();
        let mine = || listed(&person, identity.certificate.public_bytes().unwrap());
        let theirs = || listed(&person, sibling.certificate.public_bytes().unwrap());
        let calls = std::cell::Cell::new(0);

        client.apply_devices(vec![mine(), theirs()], counting(&calls))?;
        client.apply_devices(vec![mine(), theirs()], counting(&calls))?;
        assert_eq!(calls.get(), 2);
        assert_eq!(client.devices().count(), 2);

        // A device the server stops listing leaves the cache, so it is checked again.
        client.apply_devices(vec![mine()], counting(&calls))?;
        assert_eq!(client.verified.len(), 1);
        client.apply_devices(vec![mine(), theirs()], counting(&calls))?;
        assert_eq!(calls.get(), 3);
        Ok(())
    }

    #[tokio::test]
    async fn a_changed_device_certificate_is_verified_again() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let server = Server::for_test(2, profile.path());
        let (words, identity) = DeviceIdentity::create("reader")?;
        let sibling = DeviceIdentity::add_device(&words, "sibling")?;
        let (_, stranger) = DeviceIdentity::create("stranger")?;
        let mut client = test_client(&server, &identity).await?;
        let person = *identity.certificate.person_id();
        let bytes = sibling.certificate.public_bytes()?.to_vec();
        let calls = std::cell::Cell::new(0);
        client.apply_devices(vec![listed(&person, &bytes)], counting(&calls))?;
        let id = encode(sibling.certificate.signing_key().as_bytes());
        assert!(client.device(&id).is_some());

        // Same device key, one bit of its creation time flipped: the signature fails.
        let mut tampered = bytes.clone();
        let created_at = tampered.len() - 64 - 32 - 1;
        tampered[created_at] ^= 1;
        assert!(
            client
                .apply_devices(vec![listed(&person, &tampered)], counting(&calls))
                .is_err()
        );
        assert_eq!(calls.get(), 2);

        // The same bytes claimed for another person are checked, and rejected, too.
        let other = *stranger.certificate.person_id();
        assert!(
            client
                .apply_devices(vec![listed(&other, &bytes)], counting(&calls))
                .is_err()
        );
        assert_eq!(calls.get(), 3);
        // A rejected list changes nothing.
        assert_eq!(client.device(&id).map(|c| *c.person_id()), Some(person));
        Ok(())
    }

    #[tokio::test]
    async fn a_revoked_device_is_dropped_even_when_its_certificate_is_cached() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let server = Server::for_test(2, profile.path());
        let (words, identity) = DeviceIdentity::create("reader")?;
        let sibling = DeviceIdentity::add_device(&words, "removed")?;
        let mut client = test_client(&server, &identity).await?;
        let person = *identity.certificate.person_id();
        let theirs = || listed(&person, sibling.certificate.public_bytes().unwrap());
        let calls = std::cell::Cell::new(0);
        client.apply_devices(vec![theirs()], counting(&calls))?;
        let id = encode(sibling.certificate.signing_key().as_bytes());
        assert!(client.device(&id).is_some());

        let removal = crate::identity::revoke_device(
            &words,
            &person,
            sibling.certificate.signing_key().to_bytes(),
        )?;
        assert!(
            client
                .revocations
                .observe(&person, &encode(&removal.to_bytes()))?
        );
        client.apply_devices(vec![theirs()], counting(&calls))?;
        assert_eq!(calls.get(), 1);
        assert!(client.device(&id).is_none());
        assert_eq!(client.devices().count(), 0);
        Ok(())
    }

    fn made_up_device(seed: u8) -> [u8; 32] {
        ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
            .verifying_key()
            .to_bytes()
    }

    fn signed(words: &str, person: &PersonId, device: [u8; 32]) -> Result<(String, String)> {
        let record = crate::identity::revoke_device(words, person, device)?;
        Ok((encode(person), encode(&record.to_bytes())))
    }

    #[tokio::test]
    async fn a_flood_of_revocations_does_not_stop_key_sync() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let server = Server::for_test(3, profile.path());
        let (words, identity) = DeviceIdentity::create("reader")?;
        let sibling = DeviceIdentity::add_device(&words, "sibling")?;
        let (member_words, member) = DeviceIdentity::create("member")?;
        let member_device = DeviceIdentity::add_device(&member_words, "member device")?;
        let (stranger_words, stranger) = DeviceIdentity::create("stranger")?;
        let mut client = test_client(&server, &identity).await?;
        let me = *identity.certificate.person_id();
        let them = *member.certificate.person_id();
        let outsider = *stranger.certificate.person_id();
        client.apply_devices(
            vec![
                listed(&me, identity.certificate.public_bytes()?),
                listed(&them, member.certificate.public_bytes()?),
                listed(&them, member_device.certificate.public_bytes()?),
            ],
            DeviceCertificate::verify_public,
        )?;
        let cap = super::super::revocations::MAX_PER_REPLY;
        // More non-member records than a reply may hold: ignored, not an error.
        let mut flood = vec![signed(&stranger_words, &outsider, made_up_device(1))?; cap + 1];
        flood.push(signed(
            &member_words,
            &them,
            member_device.certificate.signing_key().to_bytes(),
        )?);
        // A member's made-up devices past the cap, then this account's own removal last.
        flood.extend(vec![
            signed(&member_words, &them, made_up_device(2))?;
            cap + 1
        ]);
        flood.push(signed(
            &words,
            &me,
            sibling.certificate.signing_key().to_bytes(),
        )?);
        client.apply_revocations(&flood);
        assert!(!client.revocations.allows(&sibling.certificate));
        assert!(client.take_own_revocations_changed());
        assert!(!client.revocations.allows(&member_device.certificate));
        assert!(
            client
                .revocations
                .check(&outsider, &made_up_device(1))
                .is_ok()
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_full_revocation_store_still_takes_own_removals() -> Result<()> {
        let profile = tempfile::tempdir()?;
        let server = Server::for_test(3, profile.path());
        let (words, identity) = DeviceIdentity::create("reader")?;
        let sibling = DeviceIdentity::add_device(&words, "sibling")?;
        let (known_words, known) = DeviceIdentity::create("known")?;
        let (new_words, newcomer) = DeviceIdentity::create("newcomer")?;
        let mut client = test_client(&server, &identity).await?;
        let me = *identity.certificate.person_id();
        client.apply_devices(
            [&identity, &known, &newcomer]
                .into_iter()
                .map(|device| {
                    let cert = &device.certificate;
                    listed(cert.person_id(), cert.public_bytes().unwrap())
                })
                .collect(),
            DeviceCertificate::verify_public,
        )?;
        let (known, newcomer) = (
            *known.certificate.person_id(),
            *newcomer.certificate.person_id(),
        );
        let first = signed(&known_words, &known, made_up_device(1))?;
        client.apply_revocations(std::slice::from_ref(&first));
        // Other people's records filled the profile's store.
        let store = profile.path().join("revocations");
        for i in 1..1024u32 {
            std::fs::create_dir(store.join(format!("{i:064x}")))?;
        }
        client.apply_revocations(&[
            signed(&new_words, &newcomer, made_up_device(2))?,
            signed(&known_words, &known, made_up_device(3))?,
            signed(&words, &me, sibling.certificate.signing_key().to_bytes())?,
        ]);
        assert!(!client.revocations.allows(&sibling.certificate));
        assert!(
            client
                .revocations
                .check(&known, &made_up_device(3))
                .is_err()
        );
        assert!(
            client
                .revocations
                .check(&newcomer, &made_up_device(2))
                .is_ok()
        );
        Ok(())
    }

    /// A minimal HTTP API that answers each request listed in `routes` ("METHOD
    /// path"), 404 otherwise, and records every request it sees.
    async fn fake_api(
        routes: Vec<(&'static str, String)>,
    ) -> Result<(url::Url, std::sync::Arc<std::sync::Mutex<Vec<String>>>)> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = format!("http://{}/", listener.local_addr()?).parse()?;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buf = [0; 4096];
                let head = loop {
                    let Ok(n @ 1..) = socket.read(&mut buf).await else {
                        break None;
                    };
                    request.extend_from_slice(&buf[..n]);
                    if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        break Some(end + 4);
                    }
                };
                let Some(head) = head else { continue };
                let text = String::from_utf8_lossy(&request[..head]).to_string();
                let length = (text.lines())
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                while request.len() < head + length {
                    let Ok(n @ 1..) = socket.read(&mut buf).await else {
                        break;
                    };
                    request.extend_from_slice(&buf[..n]);
                }
                let mut line = text.lines().next().unwrap_or("").split(' ');
                let (method, path) = (line.next().unwrap_or(""), line.next().unwrap_or(""));
                let seen = format!("{method} {path}");
                let body = (routes.iter())
                    .find(|(route, _)| *route == seen)
                    .map(|(_, body)| body.as_str());
                log.lock().unwrap().push(seen);
                let reply = match body {
                    Some(body) => format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    ),
                    None => {
                        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                            .to_string()
                    }
                };
                let _ = socket.write_all(reply.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        Ok((address, seen))
    }

    /// The server lists a DM's key, committed to this device's person and the peer,
    /// before the catalog shows this device that the channel is a DM, and asks it to
    /// wrap the key for the peer's device. `wrapper` wrapped the key for this device.
    /// Returns what this device then holds for the DM (pair-bound, sender) and the
    /// requests it made.
    async fn sync_a_dm_key_learned_late(
        wrapper: &DeviceIdentity,
        me: &DeviceIdentity,
        peer: &DeviceIdentity,
    ) -> Result<(Option<(bool, PersonId)>, Vec<String>)> {
        let profile = tempfile::tempdir()?;
        let channel = [9; 32];
        let scope = Scope {
            kind: Kind::Channel,
            id: channel,
        };
        let key = keys::random_key()?;
        let (me_id, peer_id) = (*me.certificate.person_id(), *peer.certificate.person_id());
        // Anyone who knows both person IDs can make a key that commits to the pair.
        let context =
            EnvelopeContext::new_dm([1; 32], scope, 1, &key, keys::dm_pair(me_id, peer_id));
        let envelope = context.wrap(&key, &me.certificate, wrapper)?;
        let device_id =
            |identity: &DeviceIdentity| encode(identity.certificate.signing_key().as_bytes());
        let devices: Vec<_> = [me, peer, wrapper]
            .iter()
            .map(|identity| {
                listed(
                    identity.certificate.person_id(),
                    identity.certificate.public_bytes().unwrap(),
                )
            })
            .collect();
        let state = json!({
            "scopes": [{"scope": scope, "epoch": 1, "rotate": false}],
            "envelopes": [{
                "scope": scope, "epoch": 1, "device": device_id(me),
                "sender": device_id(wrapper), "commitment": encode(&context.commitment),
                "envelope": encode(&envelope),
            }],
            "pending": [{"scope": scope, "epoch": 1, "device": device_id(peer)}],
        });
        let catalog = json!({
            "channels": [{
                "id": encode(&channel), "kind": "dm", "category_id": null, "position": 0,
                "name_ct": null, "topic_ct": null, "peer": encode(&peer_id), "flags": [],
            }],
            "categories": [],
        });
        let (address, seen) = fake_api(vec![
            ("GET /v1/keys", state.to_string()),
            ("GET /v1/member-devices", serde_json::to_string(&devices)?),
            ("GET /v1/catalog", catalog.to_string()),
            ("POST /v1/keys", "{}".into()),
        ])
        .await?;
        let server = Server::for_test(2, profile.path()).at(address, [1; 32]);
        let mut client = test_client(&server, me).await?;
        // The saved pins were read (none yet), so a new DM is trusted on first use.
        client.pins_lost = false;
        client.sync().await?;
        let held = (client.keys.get(&(scope, 1))).map(|held| (held.pair_bound, held.sender));
        let seen = seen.lock().unwrap().clone();
        Ok((held, seen))
    }

    #[tokio::test]
    async fn a_dm_key_from_outside_the_dm_is_refused_when_the_dm_is_learned_late() -> Result<()> {
        let (_, me) = DeviceIdentity::create("me")?;
        let (_, peer) = DeviceIdentity::create("peer")?;
        let (_, outsider) = DeviceIdentity::create("outsider")?;
        let wrapped_onward =
            |seen: &[String]| (seen.iter()).any(|request| request == "POST /v1/keys");
        let (held, seen) = sync_a_dm_key_learned_late(&outsider, &me, &peer).await?;
        assert!(!wrapped_onward(&seen), "{seen:?}");
        assert_eq!(held, None, "kept a DM key from outside the DM");

        // The same kind of key from the peer is the pair's own: kept and wrapped onward.
        let (held, seen) = sync_a_dm_key_learned_late(&peer, &me, &peer).await?;
        assert_eq!(held, Some((true, *peer.certificate.person_id())));
        assert!(wrapped_onward(&seen), "{seen:?}");
        Ok(())
    }
}
