//! Reconnects against a plain-HTTP stand-in for the API, through the real key sync.

use std::{
    cell::Cell,
    sync::{Arc, Mutex},
};

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::keys::{KeyNeed, WrappedKey, exclusion_id};

thread_local! {
    /// Envelopes the key sync opened (decrypted and checked) on this thread.
    pub(super) static OPENS: Cell<u32> = const { Cell::new(0) };
    /// Device certificates the key sync checked on this thread.
    pub(super) static VERIFIES: Cell<u32> = const { Cell::new(0) };
}

/// Envelopes opened since the last call.
fn opens() -> u32 {
    OPENS.with(Cell::take)
}

/// Certificates checked since the last call.
fn verifies() -> u32 {
    VERIFIES.with(Cell::take)
}

/// Replies for `"METHOD /path"`: each request takes the next one and the last one
/// repeats. Status 0 never answers; a route not listed gets a 500.
type Routes = Arc<Mutex<HashMap<String, VecDeque<(u16, String)>>>>;

struct Api {
    routes: Routes,
    log: Arc<Mutex<Vec<String>>>,
    /// Each request's route and body.
    bodies: Bodies,
    url: url::Url,
}

type Bodies = Arc<Mutex<Vec<(String, String)>>>;

impl Api {
    /// Every test starts here, so the counters start from zero even when an earlier
    /// test on this thread left some behind.
    async fn start() -> Result<Self> {
        opens();
        verifies();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/", listener.local_addr()?).parse()?;
        let (routes, log) = (Routes::default(), Arc::<Mutex<Vec<String>>>::default());
        let bodies = Bodies::default();
        let (served, logged, kept) = (routes.clone(), log.clone(), bodies.clone());
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(answer(socket, served.clone(), logged.clone(), kept.clone()));
            }
        });
        Ok(Self {
            routes,
            log,
            bodies,
            url,
        })
    }

    fn set(&self, route: &str, replies: Vec<(u16, String)>) {
        let mut routes = self.routes.lock().unwrap();
        routes.insert(route.into(), replies.into());
    }

    fn keys(&self, states: &[KeyState]) {
        let replies = states
            .iter()
            .map(|state| (200, serde_json::to_string(state).unwrap()))
            .collect();
        self.set("GET /v1/keys", replies);
    }

    fn devices(&self, devices: &[&DeviceIdentity]) {
        let listed: Vec<_> = (devices.iter())
            .map(|device| {
                let cert = &device.certificate;
                (*cert.person_id(), cert.public_bytes().unwrap().to_vec())
            })
            .collect();
        self.certificates(&listed);
    }

    /// List these certificate bytes, each for the person given.
    fn certificates(&self, listed: &[(PersonId, Vec<u8>)]) {
        let listed: Vec<_> = (listed.iter())
            .map(|(person, bytes)| json!({"person": encode(person), "certificate": encode(bytes)}))
            .collect();
        self.set(
            "GET /v1/member-devices",
            vec![(200, json!(listed).to_string())],
        );
    }

    /// The catalog lists `channel` as a DM with `peer`, or as a text channel.
    fn catalog(&self, channel: Scope, peer: Option<&PersonId>) {
        let catalog = json!({"channels": [{"id": encode(&channel.id),
            "kind": if peer.is_some() { "dm" } else { "text" }, "category_id": null,
            "position": 0, "name_ct": null, "topic_ct": null,
            "peer": peer.map(|peer| encode(peer.as_slice())), "flags": []}], "categories": []});
        self.set("GET /v1/catalog", vec![(200, catalog.to_string())]);
    }

    fn asked(&self, route: &str) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|r| *r == route)
            .count()
    }

    fn server(&self, profile: &std::path::Path, server_id: [u8; 32]) -> Server {
        Server::for_test(2, profile).at(self.url.clone(), server_id)
    }
}

async fn answer(
    mut socket: tokio::net::TcpStream,
    routes: Routes,
    log: Arc<Mutex<Vec<String>>>,
    bodies: Bodies,
) -> std::io::Result<()> {
    let mut request = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        let read = socket.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        request.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&request);
        if let Some(end) = text.find("\r\n\r\n") {
            let length = (text[..end].lines())
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            if request.len() >= end + 4 + length {
                break;
            }
        }
    }
    let text = String::from_utf8_lossy(&request);
    let mut line = text.lines().next().unwrap_or_default().split(' ');
    let route = format!(
        "{} {}",
        line.next().unwrap_or_default(),
        line.next().unwrap_or_default()
    );
    log.lock().unwrap().push(route.clone());
    let body = text.split_once("\r\n\r\n").map(|(_, body)| body.to_owned());
    bodies
        .lock()
        .unwrap()
        .push((route.clone(), body.unwrap_or_default()));
    let (status, body) = {
        let mut routes = routes.lock().unwrap();
        match routes.get_mut(&route) {
            Some(replies) if replies.len() > 1 => replies.pop_front().unwrap(),
            Some(replies) => replies.front().cloned().unwrap(),
            None => (500, "{}".into()),
        }
    };
    if status == 0 {
        std::future::pending::<()>().await;
    }
    // A 429 asks for a seven seconds' wait.
    let retry = if status == 429 {
        "Retry-After: 7\r\n"
    } else {
        ""
    };
    let reply = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{retry}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(reply.as_bytes()).await
}

/// An event socket nobody reads from; key sync doesn't need one.
async fn events() -> Result<EventStream> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let socket = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
    Ok(EventStream::from_raw_socket(
        tokio_tungstenite::MaybeTlsStream::Plain(crate::route::RouteStream::Direct(socket)),
        tokio_tungstenite::tungstenite::protocol::Role::Client,
        None,
    )
    .await)
}

fn session() -> Session {
    Session {
        token: String::new(),
        expires_at: 0,
    }
}

async fn connect<'a>(
    server: &'a Server,
    identity: &'a DeviceIdentity,
    dms: Option<HashMap<[u8; 32], DmPin>>,
    earlier: &Verified,
) -> Result<KeyClient<'a>> {
    KeyClient::start(server, identity, &session(), dms, events().await?, earlier).await
}

/// `key` for `epoch` of `scope`, wrapped to `recipient` by `sender`, under `commitment`.
fn wrap(
    server_id: [u8; 32],
    (scope, epoch): (Scope, i64),
    key: &Key,
    commitment: [u8; 32],
    recipient: &DeviceIdentity,
    sender: &DeviceIdentity,
) -> Result<WrappedKey> {
    let context = EnvelopeContext {
        server_id,
        scope,
        epoch,
        commitment,
    };
    Ok(WrappedKey {
        need: KeyNeed {
            scope,
            epoch,
            device: encode(recipient.certificate.signing_key().as_bytes()),
        },
        sender: encode(sender.certificate.signing_key().as_bytes()),
        commitment,
        envelope: encode(&context.wrap(key, &recipient.certificate, sender)?),
        excluded: Excluded::new(),
    })
}

/// Like `wrap`, but a hybrid (X-Wing) envelope to `recipient`'s v3 certificate.
fn wrap_hybrid(
    server_id: [u8; 32],
    slot: (Scope, i64),
    key: &Key,
    commitment: [u8; 32],
    recipient: &DeviceIdentity,
    sender: &DeviceIdentity,
) -> Result<WrappedKey> {
    let mut wrapped = wrap(server_id, slot, key, commitment, recipient, sender)?;
    let context = EnvelopeContext {
        server_id,
        scope: slot.0,
        epoch: slot.1,
        commitment,
    };
    let person = *recipient.certificate.person_id();
    let v3 = crate::identity::PqCertificate::verify(person, &recipient.pq_certificate()?)?;
    wrapped.envelope = encode(&context.wrap_hybrid(key, &v3, sender)?);
    Ok(wrapped)
}

fn plain(server_id: [u8; 32], slot: (Scope, i64), key: &Key) -> [u8; 32] {
    EnvelopeContext::new(server_id, slot.0, slot.1, key).commitment
}

fn state(scopes: &[(Scope, i64)], envelopes: Vec<WrappedKey>) -> KeyState {
    KeyState {
        supports_exclusions: false,
        revocations: Vec::new(),
        scopes: (scopes.iter())
            .map(|&(scope, epoch)| ScopeState {
                scope,
                epoch,
                rotate: false,
                excluded: Excluded::new(),
            })
            .collect(),
        envelopes,
        pending: Vec::new(),
    }
}

const SERVER: [u8; 32] = [1; 32];

fn space() -> Scope {
    Scope {
        kind: Kind::Space,
        id: SERVER,
    }
}

fn channel(id: u8) -> Scope {
    Scope {
        kind: Kind::Channel,
        id: [id; 32],
    }
}

#[tokio::test]
async fn a_reconnect_reuses_listed_keys_and_drops_the_rest() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    let (words, me) = DeviceIdentity::create("reader")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let held: Vec<_> = (0..2)
        .map(|_| keys::random_key())
        .collect::<Result<_, _>>()?;
    let listed: Vec<_> = (1..=2)
        .map(|epoch| {
            let slot = (space(), epoch);
            let key = &held[epoch as usize - 1];
            wrap(SERVER, slot, key, plain(SERVER, slot, key), &me, &sibling)
        })
        .collect::<Result<_>>()?;
    api.devices(&[&me, &sibling]);
    api.keys(&[state(&[(space(), 2)], listed.clone())]);
    let mut live = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    assert_eq!(opens(), 2);

    // The server lists only epoch 1 now.
    api.keys(&[state(&[(space(), 2)], listed[..1].to_vec())]);
    live.resume(&session(), events().await?).await?;
    assert_eq!(opens(), 0, "an unchanged envelope isn't opened again");
    assert!(live.key(space(), 1) == Some(&held[0]));
    assert!(
        live.key(space(), 2).is_none(),
        "a key not listed again is dropped"
    );
    Ok(())
}

#[tokio::test]
async fn a_reconnect_checks_changed_envelopes_again() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    let (words, me) = DeviceIdentity::create("reader")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let key = keys::random_key()?;
    let slot = |epoch| (space(), epoch);
    let first: Vec<_> = (1..=4)
        .map(|epoch| {
            wrap(
                SERVER,
                slot(epoch),
                &key,
                plain(SERVER, slot(epoch), &key),
                &me,
                &sibling,
            )
        })
        .collect::<Result<_>>()?;
    api.devices(&[&me, &sibling]);
    api.set("POST /v1/keys/reject", vec![(200, "{}".into())]);
    let scopes = [(space(), 4)];
    api.keys(&[state(&scopes, first.clone())]);
    let mut live = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    assert_eq!(opens(), 4);

    // Epoch 1 wrapped again, epoch 2 under changed exclusions, epoch 3 claimed by
    // another device; epoch 4 unchanged. The server drops what this device rejects.
    let mut changed = first.clone();
    changed[0] = wrap(SERVER, slot(1), &key, first[0].commitment, &me, &sibling)?;
    assert_ne!(changed[0].envelope, first[0].envelope);
    let other = exclusion_id(me.certificate.person_id(), &[7; 32]);
    changed[1].excluded = Excluded::from([other]);
    changed[2].sender = encode(me.certificate.signing_key().as_bytes());
    let kept = vec![changed[0].clone(), changed[3].clone()];
    api.keys(&[state(&scopes, changed), state(&scopes, kept)]);
    live.resume(&session(), events().await?).await?;
    // Epochs 1 and 3 were opened again; epoch 2 failed its commitment as when fresh.
    assert_eq!(opens(), 2);
    assert_eq!(api.asked("POST /v1/keys/reject"), 2);
    assert!(live.key(space(), 1) == Some(&key));
    assert!(live.key(space(), 2).is_none() && live.key(space(), 3).is_none());
    assert!(live.key(space(), 4) == Some(&key));
    Ok(())
}

#[tokio::test]
async fn a_reconnect_drops_keys_from_removed_senders_and_outside_a_dm() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    let (words, me) = DeviceIdentity::create("reader")?;
    let revoked = DeviceIdentity::add_device(&words, "revoked")?;
    let (_, unlisted) = DeviceIdentity::create("left")?;
    let (_, peer) = DeviceIdentity::create("peer")?;
    let (_, stranger) = DeviceIdentity::create("stranger")?;
    let key = keys::random_key()?;
    let listed = [
        ((space(), 1), &revoked),
        ((space(), 2), &unlisted),
        ((channel(5), 1), &peer),
    ]
    .into_iter()
    .map(|(slot, sender)| wrap(SERVER, slot, &key, plain(SERVER, slot, &key), &me, sender))
    .collect::<Result<Vec<_>>>()?;
    let scopes = [(space(), 2), (channel(5), 1)];
    api.devices(&[&me, &revoked, &unlisted, &peer]);
    api.keys(&[state(&scopes, listed)]);
    let mut live = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    assert_eq!(opens(), 3);

    // One sender is revoked, one no longer listed, and channel 5 turns out to be a DM
    // with someone else. The server still lists every envelope.
    let person = *me.certificate.person_id();
    let removal = crate::identity::revoke_device(
        &words,
        &person,
        revoked.certificate.signing_key().to_bytes(),
    )?;
    assert!(
        live.revocations
            .observe(&person, &encode(&removal.to_bytes()))?
    );
    api.devices(&[&me, &revoked, &peer]);
    let pin = DmPin::With {
        peer: *stranger.certificate.person_id(),
        anchor: None,
    };
    live.dms.insert(channel(5).id, pin);
    live.resume(&session(), events().await?).await?;
    assert!(live.key(space(), 1).is_none(), "revoked sender");
    assert!(live.key(space(), 2).is_none(), "sender no longer listed");
    assert!(live.key(channel(5), 1).is_none(), "sender outside the DM");
    assert_eq!(opens(), 0);
    Ok(())
}

#[tokio::test]
async fn another_server_or_device_does_not_reuse_keys() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    let (words, me) = DeviceIdentity::create("reader")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let other = DeviceIdentity::add_device(&words, "other")?;
    let key = keys::random_key()?;
    let slot = (space(), 1);
    let listed = wrap(SERVER, slot, &key, plain(SERVER, slot, &key), &me, &sibling)?;
    api.devices(&[&me, &sibling, &other]);
    api.set("POST /v1/keys/reject", vec![(200, "{}".into())]);
    api.keys(&[state(&[slot], vec![listed.clone()])]);
    let live = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    assert_eq!(opens(), 1);
    let earlier = live.verified();

    // The same listing on a server with another ID, and for another device: each is
    // opened afresh, fails, and is rejected.
    let elsewhere = api.server(profile.path(), [2; 32]);
    for (server, identity) in [(&elsewhere, &me), (&server, &other)] {
        api.keys(&[state(&[slot], vec![listed.clone()]), state(&[slot], vec![])]);
        let client = connect(server, identity, Some(HashMap::new()), &earlier).await?;
        assert_eq!(opens(), 1);
        assert!(client.key(space(), 1).is_none());
    }
    assert_eq!(api.asked("POST /v1/keys/reject"), 2);
    Ok(())
}

#[tokio::test]
async fn a_failed_or_dropped_reconnect_leaves_the_client_as_it_was() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    let (words, me) = DeviceIdentity::create("reader")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let (_, peer) = DeviceIdentity::create("peer")?;
    let key = keys::random_key()?;
    let slot = (space(), 1);
    let listed = wrap(SERVER, slot, &key, plain(SERVER, slot, &key), &me, &sibling)?;
    api.devices(&[&me, &sibling, &peer]);
    api.keys(&[state(&[slot], vec![listed.clone()])]);
    let mut live = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;

    // The next sync learns a DM key made for this pair, then fails (the server
    // refuses a rejection) before it completes.
    let dm = channel(9);
    let dm_key = keys::random_key()?;
    let pair = keys::dm_pair(*me.certificate.person_id(), *peer.certificate.person_id());
    let commitment = EnvelopeContext::new_dm(SERVER, dm, 1, &dm_key, pair).commitment;
    let mut broken = wrap(SERVER, (dm, 2), &dm_key, commitment, &me, &peer)?;
    broken.envelope = encode(&[0; 8]);
    let envelopes = vec![
        listed,
        wrap(SERVER, (dm, 1), &dm_key, commitment, &me, &peer)?,
        broken,
    ];
    api.keys(&[state(&[slot, (dm, 2)], envelopes)]);
    api.catalog(dm, Some(peer.certificate.person_id()));
    api.set("POST /v1/keys/reject", vec![(500, "{}".into())]);
    assert_eq!(opens(), 1);
    assert!(live.resume(&session(), events().await?).await.is_err());
    assert_eq!(opens(), 2, "the DM key and the broken one");
    assert_eq!(
        api.asked("GET /v1/catalog"),
        1,
        "the failed sync learned the DM"
    );
    assert!(live.key(dm, 1).is_none());
    assert!(live.dms().is_empty());
    assert!(live.key(space(), 1) == Some(&key));

    // A reconnect dropped while waiting on the server changes nothing either.
    api.set("GET /v1/keys", vec![(0, String::new())]);
    let fresh = session();
    let resumed = live.resume(&fresh, events().await?);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), resumed)
            .await
            .is_err()
    );
    assert!(live.key(space(), 1) == Some(&key));
    assert_eq!(live.verified().keys.len(), 1);
    assert_eq!(live.verified().certificates.len(), 3);
    assert_eq!(opens(), 0);
    Ok(())
}

#[tokio::test]
async fn a_reconnect_reuses_certificate_checks_only_for_the_same_bytes() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    let (words, me) = DeviceIdentity::create("reader")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let (_, peer) = DeviceIdentity::create("peer")?;
    let key = keys::random_key()?;
    let slot = (space(), 1);
    let listed = wrap(SERVER, slot, &key, plain(SERVER, slot, &key), &me, &sibling)?;
    api.devices(&[&me, &sibling, &peer]);
    api.keys(&[state(&[slot], vec![listed])]);
    let mut live = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    assert_eq!(verifies(), 3);
    live.resume(&session(), events().await?).await?;
    assert_eq!(verifies(), 0, "unchanged certificates aren't checked again");

    // Changed bytes for a cached device, or its bytes claimed for another person,
    // are checked, fail, and fail the reconnect.
    let cert = |device: &DeviceIdentity| -> Result<_> {
        Ok((
            *device.certificate.person_id(),
            device.certificate.public_bytes()?.to_vec(),
        ))
    };
    let mut tampered = cert(&sibling)?;
    let created_at = tampered.1.len() - 64 - 32 - 1;
    tampered.1[created_at] ^= 1;
    let mut claimed = cert(&sibling)?;
    claimed.0 = *peer.certificate.person_id();
    for changed in [tampered, claimed] {
        api.certificates(&[cert(&me)?, changed, cert(&peer)?]);
        assert!(live.resume(&session(), events().await?).await.is_err());
        assert_eq!(verifies(), 1);
    }

    // A device no longer listed leaves the cache, so it is checked again later.
    api.devices(&[&me, &peer]);
    live.resume(&session(), events().await?).await?;
    assert_eq!(verifies(), 0);
    assert_eq!(live.verified().certificates.len(), 2);
    api.devices(&[&me, &sibling, &peer]);
    live.resume(&session(), events().await?).await?;
    assert_eq!(verifies(), 1);

    // A removed device stays out although its certificate check is cached.
    let person = *me.certificate.person_id();
    let removal = crate::identity::revoke_device(
        &words,
        &person,
        sibling.certificate.signing_key().to_bytes(),
    )?;
    assert!(
        live.revocations
            .observe(&person, &encode(&removal.to_bytes()))?
    );
    live.resume(&session(), events().await?).await?;
    assert_eq!(verifies(), 0);
    assert!(
        live.device(&encode(sibling.certificate.signing_key().as_bytes()))
            .is_none()
    );
    assert_eq!(live.devices().count(), 2);
    assert!(live.key(space(), 1).is_none());
    Ok(())
}

#[tokio::test]
async fn a_removal_in_the_reconnect_reply_stops_reusing_that_device_s_key() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    let (_, me) = DeviceIdentity::create("reader")?;
    let (peer_words, peer) = DeviceIdentity::create("peer")?;
    let phone = DeviceIdentity::add_device(&peer_words, "peer phone")?;
    let key = keys::random_key()?;
    let slot = (channel(4), 1);
    let listed = wrap(SERVER, slot, &key, plain(SERVER, slot, &key), &me, &phone)?;
    api.devices(&[&me, &peer, &phone]);
    api.keys(&[state(&[slot], vec![listed.clone()])]);
    let mut live = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    assert_eq!(opens(), 1);

    let person = *peer.certificate.person_id();
    let phone_key = phone.certificate.signing_key().to_bytes();
    let removal = crate::identity::revoke_device(&peer_words, &person, phone_key)?;
    let mut reply = state(&[slot], vec![listed]);
    reply.revocations = vec![(encode(&person), encode(&removal.to_bytes()))];
    api.keys(&[reply]);
    live.resume(&session(), events().await?).await?;
    assert_eq!(opens(), 0);
    assert!(live.key(slot.0, 1).is_none());
    assert!(live.device(&encode(&phone_key)).is_none());
    Ok(())
}

#[tokio::test]
async fn a_carried_dm_key_needs_the_same_pin() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    let (_, me) = DeviceIdentity::create("reader")?;
    let (_, peer) = DeviceIdentity::create("peer")?;
    let (_, stranger) = DeviceIdentity::create("stranger")?;
    let dm = channel(6);
    let key = keys::random_key()?;
    let peer_id = *peer.certificate.person_id();
    let pair = keys::dm_pair(*me.certificate.person_id(), peer_id);
    let commitment = EnvelopeContext::new_dm(SERVER, dm, 1, &key, pair).commitment;
    let listed = wrap(SERVER, (dm, 1), &key, commitment, &me, &peer)?;
    api.devices(&[&me, &peer]);
    api.set("POST /v1/keys/reject", vec![(200, "{}".into())]);
    api.keys(&[state(&[(dm, 1)], vec![listed.clone()])]);
    let pins = HashMap::from([(
        dm.id,
        DmPin::With {
            peer: peer_id,
            anchor: None,
        },
    )]);
    let mut lost = connect(&server, &me, Some(pins.clone()), &Verified::default()).await?;
    let mut relabelled = connect(&server, &me, Some(pins.clone()), &Verified::default()).await?;
    let mut unpinned = connect(&server, &me, Some(pins), &Verified::default()).await?;
    for client in [&lost, &relabelled, &unpinned] {
        assert_eq!(client.dm_history_epoch(dm.id, 1), Some(true));
    }

    // The saved pins are lost: the DM is blocked, its key not taken.
    lost.pins_lost = true;
    api.catalog(dm, Some(&peer_id));
    lost.resume(&session(), events().await?).await?;
    assert!(lost.key(dm, 1).is_none());

    // Pinned to someone else: the key's sender is outside the DM.
    let pin = DmPin::With {
        peer: *stranger.certificate.person_id(),
        anchor: None,
    };
    relabelled.dms.insert(dm.id, pin);
    relabelled.resume(&session(), events().await?).await?;
    assert!(relabelled.key(dm, 1).is_none());

    // Not a DM any more: a key committed to the pair fails a plain channel's check.
    unpinned.dms.clear();
    api.catalog(dm, None);
    api.keys(&[state(&[(dm, 1)], vec![listed]), state(&[(dm, 1)], vec![])]);
    unpinned.resume(&session(), events().await?).await?;
    assert!(unpinned.key(dm, 1).is_none());
    assert_eq!(api.asked("POST /v1/keys/reject"), 1);
    Ok(())
}

#[tokio::test]
async fn protocol_three_reuses_keys_under_exclusions_but_not_stripped_ones() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = Server::for_test(3, profile.path()).at(api.url.clone(), SERVER);
    let (words, me) = DeviceIdentity::create("reader")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let key = keys::random_key()?;
    let slot = (space(), 1);
    let excluded = Excluded::from([exclusion_id(me.certificate.person_id(), &[7; 32])]);
    let commitment = EnvelopeContext::new(SERVER, slot.0, slot.1, &key)
        .excluding(&excluded)
        .commitment;
    let mut listed = wrap(SERVER, slot, &key, commitment, &me, &sibling)?;
    listed.excluded = excluded;
    api.devices(&[&me, &sibling]);
    api.set("POST /v1/keys/reject", vec![(200, "{}".into())]);
    api.keys(&[state(&[slot], vec![listed.clone()])]);
    let mut live = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    assert_eq!(opens(), 1);
    live.resume(&session(), events().await?).await?;
    assert_eq!(opens(), 0);
    assert!(live.key(space(), 1) == Some(&key));

    // The server leaves out the exclusion the key was committed under.
    let mut stripped = listed;
    stripped.excluded = Excluded::new();
    api.keys(&[state(&[slot], vec![stripped]), state(&[slot], vec![])]);
    live.resume(&session(), events().await?).await?;
    assert!(live.key(space(), 1).is_none());
    assert_eq!(api.asked("POST /v1/keys/reject"), 1);
    Ok(())
}

#[tokio::test]
async fn wraps_skip_the_pause_on_connect_and_later_wait_for_next_step() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    let (words, me) = DeviceIdentity::create("reader")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let (_, newcomer) = DeviceIdentity::create("newcomer")?;
    let key = keys::random_key()?;
    let slot = (space(), 1);
    let held = wrap(SERVER, slot, &key, plain(SERVER, slot, &key), &me, &sibling)?;
    let mut listed = state(&[slot], vec![held]);
    listed.pending = vec![KeyNeed {
        scope: space(),
        epoch: 1,
        device: encode(newcomer.certificate.signing_key().as_bytes()),
    }];
    api.devices(&[&me, &sibling, &newcomer]);
    api.keys(&[listed]);
    api.set("POST /v1/keys", vec![(200, "{}".into())]);

    // An event socket kept open, so `next_step` waits on it.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let socket = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
    let _peer = listener.accept().await?;
    let stream = EventStream::from_raw_socket(
        tokio_tungstenite::MaybeTlsStream::Plain(crate::route::RouteStream::Direct(socket)),
        tokio_tungstenite::tungstenite::protocol::Role::Client,
        None,
    )
    .await;
    let started = std::time::Instant::now();
    let mut live = KeyClient::start(
        &server,
        &me,
        &session(),
        Some(HashMap::new()),
        stream,
        &Verified::default(),
    )
    .await?;
    assert_eq!(api.asked("POST /v1/keys"), 1, "wrapped while connecting");

    // Later needs wait for a timer instead of pausing the sync.
    live.defer_wraps();
    live.sync().await?;
    assert_eq!(api.asked("POST /v1/keys"), 1, "wrapped without the pause");
    assert!(started.elapsed() < Duration::from_secs(2), "paused inline");
    let step = tokio::time::timeout(Duration::from_secs(5), live.next_step()).await??;
    assert!(matches!(step, Some(Step::Wrap)));

    // A sync that fails after the pause keeps the wraps for a later try.
    api.set("POST /v1/keys", vec![(500, "{}".into())]);
    assert!(live.sync().await.is_err());
    assert!(
        live.wrap_at
            .is_some_and(|at| at > std::time::Instant::now()),
        "the wraps were dropped"
    );
    api.set("POST /v1/keys", vec![(200, "{}".into())]);
    live.wrap_at = Some(std::time::Instant::now());
    live.sync_queued().await?;
    assert_eq!(api.asked("POST /v1/keys"), 3, "not wrapped after the pause");
    assert!(live.wrap_at.is_none());

    // A reconnect keeps deferring.
    live.resume(&session(), events().await?).await?;
    assert!(live.defer_wraps);
    Ok(())
}

#[tokio::test]
async fn a_sender_missing_from_the_device_list_is_looked_up_again() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    let (words, me) = DeviceIdentity::create("reader")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let key = keys::random_key()?;
    let slot = (space(), 1);
    let held = wrap(SERVER, slot, &key, plain(SERVER, slot, &key), &me, &sibling)?;
    api.keys(&[state(&[slot], vec![held])]);
    // The sibling registered between the device list and the key state.
    let listed = |devices: &[&DeviceIdentity]| {
        let rows: Vec<_> = (devices.iter())
            .map(|device| {
                let cert = &device.certificate;
                json!({"person": encode(cert.person_id()),
                    "certificate": encode(cert.public_bytes().unwrap())})
            })
            .collect();
        (200, json!(rows).to_string())
    };
    api.set(
        "GET /v1/member-devices",
        vec![listed(&[&me]), listed(&[&me, &sibling])],
    );
    let live = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    assert!(live.key(space(), 1) == Some(&key), "the key was skipped");
    assert_eq!(api.asked("GET /v1/member-devices"), 2);
    Ok(())
}

#[tokio::test]
async fn only_the_epoch_creator_wraps_without_waiting() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    let (words, me) = DeviceIdentity::create("reader")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let (_, newcomer) = DeviceIdentity::create("newcomer")?;
    let key = keys::random_key()?;
    let slot = (space(), 1);
    let commitment = plain(SERVER, slot, &key);
    let need = [KeyNeed {
        scope: space(),
        epoch: 1,
        device: encode(newcomer.certificate.signing_key().as_bytes()),
    }];
    api.devices(&[&me, &sibling, &newcomer]);

    // This device made the epoch: its own envelope is from itself.
    let made = wrap(SERVER, slot, &key, commitment, &me, &me)?;
    api.keys(&[state(&[slot], vec![made])]);
    let creator = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    assert_eq!(creator.wrap_turn(&need), Duration::ZERO);

    // Any other holder waits at least a turn, also when it ranks first.
    let given = wrap(SERVER, slot, &key, commitment, &sibling, &me)?;
    api.keys(&[state(&[slot], vec![given])]);
    let holder = connect(
        &server,
        &sibling,
        Some(HashMap::new()),
        &Verified::default(),
    )
    .await?;
    assert!(holder.wrap_turn(&need) >= TURN_MAX / TURNS);
    Ok(())
}

/// An event socket and the server's end of it, to send events on.
async fn event_pair() -> Result<(
    EventStream,
    tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let socket = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
    let (peer, _) = listener.accept().await?;
    let role = tokio_tungstenite::tungstenite::protocol::Role::Client;
    let events = EventStream::from_raw_socket(
        tokio_tungstenite::MaybeTlsStream::Plain(crate::route::RouteStream::Direct(socket)),
        role,
        None,
    )
    .await;
    let role = tokio_tungstenite::tungstenite::protocol::Role::Server;
    let peer = tokio_tungstenite::WebSocketStream::from_raw_socket(peer, role, None).await;
    Ok((events, peer))
}

/// A rotation the server asks for, for a device that isn't first in line, driven the way
/// the bot (`defer`: the desktop app) does: `next_step` in a `select!` against a voice
/// room's events every 20 ms.
async fn rotate_among_room_events(defer: bool) -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    let (_, me) = DeviceIdentity::create("bot")?;
    let mut members = vec![me];
    for n in 0..3 {
        members.push(DeviceIdentity::create(&format!("member {n}"))?.1);
    }
    let ids: Vec<_> = (members.iter())
        .map(|device| encode(device.certificate.signing_key().as_bytes()))
        .collect();
    let turn = |epoch| {
        let task = turn_task(b"rotate", space(), epoch, "");
        turn_delay(&task, &ids[0], ids.iter().map(String::as_str))
    };
    // A turn of two steps or more leaves slack for a loaded machine.
    let epoch = (1..)
        .find(|&epoch| turn(epoch) >= Duration::from_millis(500))
        .unwrap();
    api.devices(&members.iter().collect::<Vec<_>>());
    api.keys(&[state(&[(space(), epoch)], vec![])]);
    api.set("POST /v1/keys/epochs", vec![(200, "{}".into())]);
    let (events, mut peer) = event_pair().await?;
    let me = &members[0];
    let mut live = KeyClient::start(
        &server,
        me,
        &session(),
        Some(HashMap::new()),
        events,
        &Verified::default(),
    )
    .await?;
    assert_eq!(
        live.turn_delay(&turn_task(b"rotate", space(), epoch, ""), None),
        turn(epoch)
    );
    if defer {
        live.defer_wraps();
    }

    // A member leaves: the server asks for a rotation and says so.
    let mut rotating = state(&[(space(), epoch)], vec![]);
    rotating.scopes[0].rotate = true;
    api.keys(&[rotating]);
    let started = std::time::Instant::now();
    if !defer {
        // A sync dropped while it waits keeps its place: the next one doesn't start over.
        let dropped = tokio::time::timeout(turn(epoch) * 4 / 5, live.sync()).await;
        assert!(dropped.is_err(), "didn't wait its turn");
    }
    let left = json!({"type": "member_changed", "device": null,
        "person": encode(members[1].certificate.person_id())});
    peer.send(Message::Text(left.to_string().into())).await?;
    tokio::spawn(async move { while peer.next().await.is_some() {} });

    let mut room = tokio::time::interval(Duration::from_millis(20));
    let mut room_events = 0;
    let rotated = async {
        while api.asked("POST /v1/keys/epochs") == 0 {
            tokio::select! {
                _ = room.tick() => room_events += 1,
                step = live.next_step() => match step? {
                    Some(Step::Sync) => {
                        live.sync_queued().await?;
                        if defer {
                            assert!(started.elapsed() < turn(epoch), "the sync waited its turn");
                        }
                    }
                    Some(Step::Wrap) => live.sync().await?,
                    Some(Step::Update(_)) => (),
                    None => anyhow::bail!("event stream closed"),
                },
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    tokio::time::timeout(Duration::from_secs(10), rotated)
        .await
        .context("never rotated")??;
    let took = started.elapsed();
    assert!(took >= turn(epoch), "rotated before its turn");
    assert!(
        took < turn(epoch) * 3 / 2,
        "started its turn over: {took:?}"
    );
    if defer {
        assert!(room_events > 10, "{room_events} room events while waiting");
    }
    Ok(())
}

#[tokio::test]
async fn a_rotation_turn_comes_although_room_events_keep_coming() -> Result<()> {
    rotate_among_room_events(false).await
}

#[tokio::test]
async fn a_deferred_rotation_turn_comes_through_next_step() -> Result<()> {
    rotate_among_room_events(true).await
}

/// Four members, and an epoch of the space whose rotation is not the first one's turn.
fn rotation_members() -> Result<(Vec<DeviceIdentity>, i64, Duration)> {
    let mut members = Vec::new();
    for n in 0..4 {
        members.push(DeviceIdentity::create(&format!("member {n}"))?.1);
    }
    let ids: Vec<_> = (members.iter())
        .map(|device| encode(device.certificate.signing_key().as_bytes()))
        .collect();
    let turn = |epoch| {
        let task = turn_task(b"rotate", space(), epoch, "");
        turn_delay(&task, &ids[0], ids.iter().map(String::as_str))
    };
    let epoch = (1..)
        .find(|&epoch| turn(epoch) >= Duration::from_millis(500))
        .unwrap();
    Ok((members, epoch, turn(epoch)))
}

fn rotating(epoch: i64) -> KeyState {
    let mut rotating = state(&[(space(), epoch)], vec![]);
    rotating.scopes[0].rotate = true;
    rotating
}

#[tokio::test]
async fn a_failed_sync_keeps_a_held_rotation() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    let (members, epoch, _) = rotation_members()?;
    api.devices(&members.iter().collect::<Vec<_>>());
    api.keys(&[rotating(epoch)]);
    api.set("POST /v1/keys/epochs", vec![(200, "{}".into())]);
    let (events, _peer) = event_pair().await?;
    let mut live = KeyClient::start_with(
        &server,
        &members[0],
        &session(),
        Some(HashMap::new()),
        events,
        &Verified::default(),
        true,
    )
    .await?;
    assert!(live.rotate_held, "not held for its turn");

    // An unrelated sync fails before the turn: the rotation stays held.
    api.set("GET /v1/keys", vec![(500, "{}".into())]);
    assert!(live.sync().await.is_err());
    assert!(live.rotate_held, "the held rotation was dropped");

    // The turn comes, but its sync fails: tried again later, not right away.
    let step = tokio::time::timeout(Duration::from_secs(5), live.next_step()).await??;
    assert!(matches!(step, Some(Step::Wrap)));
    assert!(live.sync().await.is_err());
    assert!(
        (live.wrap_at).is_some_and(|at| at > std::time::Instant::now()),
        "the rotation was dropped"
    );
    assert_eq!(api.asked("POST /v1/keys/epochs"), 0);

    // The retry rotates.
    api.keys(&[rotating(epoch)]);
    live.wrap_at = Some(std::time::Instant::now());
    let step = tokio::time::timeout(Duration::from_secs(5), live.next_step()).await??;
    assert!(matches!(step, Some(Step::Wrap)));
    live.sync().await?;
    assert_eq!(api.asked("POST /v1/keys/epochs"), 1, "never rotated");
    Ok(())
}

#[tokio::test]
async fn a_caller_needing_the_key_rotates_without_waiting_its_turn() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    let (members, epoch, turn) = rotation_members()?;
    api.devices(&members.iter().collect::<Vec<_>>());
    api.keys(&[rotating(epoch)]);
    api.set("POST /v1/keys/epochs", vec![(200, "{}".into())]);
    let started = std::time::Instant::now();
    let mut live = KeyClient::start_with(
        &server,
        &members[0],
        &session(),
        Some(HashMap::new()),
        events().await?,
        &Verified::default(),
        true,
    )
    .await?;
    // Background syncs wait for the turn.
    live.sync().await?;
    assert!(live.rotate_held);
    assert_eq!(api.asked("POST /v1/keys/epochs"), 0);

    // Joining a call, inviting or sharing a file needs the key now.
    live.sync_now().await?;
    assert_eq!(api.asked("POST /v1/keys/epochs"), 1, "waited for the turn");
    assert!(started.elapsed() < turn, "waited for the turn");
    Ok(())
}

#[tokio::test]
async fn a_key_sync_fetches_the_catalog_once() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = Server::for_test(3, profile.path()).at(api.url.clone(), SERVER);
    let (words, me) = DeviceIdentity::create("reader")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let (peer_words, peer) = DeviceIdentity::create("peer")?;
    let phone = DeviceIdentity::add_device(&peer_words, "peer phone")?;
    let key = keys::random_key()?;
    let slot = (channel(8), 1);
    let held = wrap(SERVER, slot, &key, plain(SERVER, slot, &key), &me, &sibling)?;
    // A removed device keeps rotations checked, and a channel need learns the DMs.
    let person = *peer.certificate.person_id();
    let phone_key = phone.certificate.signing_key().to_bytes();
    let removal = crate::identity::revoke_device(&peer_words, &person, phone_key)?;
    let mut listed = state(&[slot], vec![held]);
    listed.revocations = vec![(encode(&person), encode(&removal.to_bytes()))];
    listed.pending = vec![KeyNeed {
        scope: slot.0,
        epoch: 1,
        device: encode(peer.certificate.signing_key().as_bytes()),
    }];
    api.devices(&[&me, &sibling, &peer, &phone]);
    api.keys(&[listed]);
    api.catalog(slot.0, None);
    api.set("GET /v1/members", vec![(200, "[]".into())]);
    api.set("POST /v1/keys", vec![(200, "{}".into())]);
    let mut live = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    assert!(live.key(slot.0, 1) == Some(&key));
    assert_eq!(api.asked("GET /v1/members"), 1, "rotations weren't checked");
    assert_eq!(api.asked("POST /v1/keys"), 1, "the need wasn't wrapped");
    assert_eq!(api.asked("GET /v1/catalog"), 1);

    // The next sync fetches it again, once.
    live.sync().await?;
    assert_eq!(api.asked("GET /v1/catalog"), 2);
    Ok(())
}

#[tokio::test]
async fn wraps_go_out_in_batches_refreshing_only_the_needs() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    let (words, me) = DeviceIdentity::create("reader")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let (_, newcomer) = DeviceIdentity::create("newcomer")?;
    // More needs than one batch: one refresh between the two.
    let epochs = WRAP_BATCH as i64 + 5;
    let mut held = Vec::new();
    for epoch in 1..=epochs {
        let key = keys::random_key()?;
        let slot = (space(), epoch);
        held.push(wrap(
            SERVER,
            slot,
            &key,
            plain(SERVER, slot, &key),
            &me,
            &sibling,
        )?);
    }
    let needs = |last| {
        let mut listed = state(&[(space(), epochs)], held.clone());
        listed.pending = (1..=last)
            .map(|epoch| KeyNeed {
                scope: space(),
                epoch,
                device: encode(newcomer.certificate.signing_key().as_bytes()),
            })
            .collect();
        listed
    };
    // The rest was met by another member before the refresh.
    let (listed, fresh) = (needs(epochs), needs(0));
    api.devices(&[&me, &sibling, &newcomer]);
    api.keys(&[listed, fresh]);
    api.set("POST /v1/keys", vec![(200, "{}".into())]);
    connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    assert_eq!(api.asked("GET /v1/keys"), 2);
    assert_eq!(
        api.asked("GET /v1/member-devices"),
        1,
        "devices listed again"
    );
    assert_eq!(
        api.asked("POST /v1/keys"),
        WRAP_BATCH,
        "the refresh kept met needs"
    );

    // A failed post fails the sync, as before.
    let fail = tempfile::tempdir()?;
    let server = api.server(fail.path(), SERVER);
    api.keys(&[needs(epochs)]);
    api.set("POST /v1/keys", vec![(500, "{}".into())]);
    assert!(
        connect(&server, &me, Some(HashMap::new()), &Verified::default())
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn wraps_asked_to_slow_down_stop_and_go_on_later() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    let (words, me) = DeviceIdentity::create("reader")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let (_, newcomer) = DeviceIdentity::create("newcomer")?;
    let epochs = WRAP_BATCH as i64 + 5;
    let mut held = Vec::new();
    for epoch in 1..=epochs {
        let key = keys::random_key()?;
        let slot = (space(), epoch);
        held.push(wrap(
            SERVER,
            slot,
            &key,
            plain(SERVER, slot, &key),
            &me,
            &sibling,
        )?);
    }
    let mut listed = state(&[(space(), epochs)], held);
    listed.pending = (1..=epochs)
        .map(|epoch| KeyNeed {
            scope: space(),
            epoch,
            device: encode(newcomer.certificate.signing_key().as_bytes()),
        })
        .collect();
    let listed = (200, serde_json::to_string(&listed)?);
    let (ok, slow) = ((200, "{}".to_string()), (429, "{}".to_string()));
    api.devices(&[&me, &sibling, &newcomer]);
    api.set("GET /v1/keys", vec![listed.clone()]);
    // The third post is asked to slow down: the posts not sent yet stop.
    api.set(
        "POST /v1/keys",
        vec![ok.clone(), ok.clone(), slow.clone(), ok.clone()],
    );
    let started = std::time::Instant::now();
    let mut live = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    let elapsed = started.elapsed();
    // Well below the 7 s Retry-After; slow CI runners need more than 1 s for the sync itself.
    assert!(elapsed < Duration::from_secs(4), "waited {elapsed:?}");
    let posted = api.asked("POST /v1/keys");
    assert!((3..WRAP_BATCH).contains(&posted), "posted {posted}");
    let due = live.wrap_cooldown.expect("the rest wasn't scheduled") - started;
    // 7 s after the 429, which came somewhere within the sync.
    assert!(
        due > Duration::from_secs(6) && due <= elapsed + Duration::from_secs(8),
        "due {due:?} after a {elapsed:?} sync"
    );

    // The next pass, once due, wraps what the server still lists, without the pause.
    live.wrap_cooldown = Some(std::time::Instant::now());
    live.sync().await?;
    assert_eq!(api.asked("POST /v1/keys"), posted + epochs as usize);
    assert!(live.wrap_cooldown.is_none());

    // A refresh between batches asked to slow down ends the pass the same way.
    api.set("GET /v1/keys", vec![listed.clone(), slow, listed]);
    live.wrap_cooldown = Some(std::time::Instant::now());
    let started = std::time::Instant::now();
    live.sync().await?;
    assert!(started.elapsed() < Duration::from_secs(4));
    assert_eq!(
        api.asked("POST /v1/keys"),
        posted + (epochs as usize) + WRAP_BATCH
    );
    assert!(
        live.wrap_cooldown
            .is_some_and(|at| at - started > Duration::from_secs(6))
    );
    Ok(())
}

#[tokio::test]
async fn a_caller_needing_the_key_gets_it_although_wraps_are_asked_to_slow_down() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    let (words, me) = DeviceIdentity::create("reader")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let (_, newcomer) = DeviceIdentity::create("newcomer")?;
    let (old, new) = (keys::random_key()?, keys::random_key()?);
    let (first, second) = ((space(), 1), (space(), 2));
    // This device made epoch 1, so it wraps it for the newcomer without waiting.
    let made = wrap(SERVER, first, &old, plain(SERVER, first, &old), &me, &me)?;
    api.devices(&[&me, &sibling, &newcomer]);
    api.keys(&[state(&[first], vec![made.clone()])]);
    let mut live = KeyClient::start_with(
        &server,
        &me,
        &session(),
        Some(HashMap::new()),
        events().await?,
        &Verified::default(),
        true,
    )
    .await?;

    // The server asks for a rotation; the sibling's epoch 2 wins the race.
    let need = KeyNeed {
        scope: space(),
        epoch: 1,
        device: encode(newcomer.certificate.signing_key().as_bytes()),
    };
    let mut rotating = state(&[first], vec![made.clone()]);
    rotating.scopes[0].rotate = true;
    rotating.pending = vec![need.clone()];
    let given = wrap(
        SERVER,
        second,
        &new,
        plain(SERVER, second, &new),
        &me,
        &sibling,
    )?;
    let mut rotated = state(&[second], vec![made, given]);
    rotated.pending = vec![need];
    api.keys(&[rotating, rotated]);
    api.set("POST /v1/keys/epochs", vec![(409, "{}".into())]);
    api.set("POST /v1/keys", vec![(429, "{}".into())]);
    live.sync_now().await?;
    assert!(live.current_key(space())? == (2, &new), "not the new key");
    assert!(live.wrap_cooldown.is_some(), "the wrap wasn't put off");

    // The wrap goes out on the next pass.
    api.set("POST /v1/keys", vec![(200, "{}".into())]);
    live.wrap_cooldown = Some(std::time::Instant::now());
    live.sync().await?;
    assert_eq!(api.asked("POST /v1/keys"), 2);
    assert!(live.wrap_cooldown.is_none());
    Ok(())
}

#[tokio::test]
async fn the_epoch_creator_waits_only_for_a_429() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    let (_, me) = DeviceIdentity::create("reader")?;
    let (_, newcomer) = DeviceIdentity::create("newcomer")?;
    let key = keys::random_key()?;
    let slot = (space(), 1);
    // This device made epoch 1: it wraps without waiting its turn.
    let made = wrap(SERVER, slot, &key, plain(SERVER, slot, &key), &me, &me)?;
    let mut listed = state(&[slot], vec![made]);
    listed.pending = vec![KeyNeed {
        scope: space(),
        epoch: 1,
        device: encode(newcomer.certificate.signing_key().as_bytes()),
    }];
    api.devices(&[&me, &newcomer]);
    api.keys(&[listed]);
    api.set("POST /v1/keys", vec![(200, "{}".into())]);
    let mut live = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    live.defer_wraps();
    assert_eq!(api.asked("POST /v1/keys"), 1);
    let later = std::time::Instant::now() + Duration::from_secs(30);

    // An ordinary pause, or a failed sync's retry, doesn't hold its wraps back.
    live.wrap_at = Some(later);
    live.sync().await?;
    assert_eq!(api.asked("POST /v1/keys"), 2);

    // A 429's wait does, until it is over.
    live.wrap_cooldown = Some(later);
    live.sync().await?;
    assert_eq!(api.asked("POST /v1/keys"), 2);
    live.wrap_cooldown = Some(std::time::Instant::now());
    live.sync().await?;
    assert_eq!(api.asked("POST /v1/keys"), 3);
    assert!(live.wrap_cooldown.is_none());
    assert!(live.wrap_at == Some(later), "the pause was changed");
    Ok(())
}

#[tokio::test]
async fn classic_and_hybrid_envelopes_open_for_the_space_channels_and_dms() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    let (words, me) = DeviceIdentity::create("reader")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let (_, peer) = DeviceIdentity::create("peer")?;
    let (text, dm) = (channel(5), channel(6));
    let peer_id = *peer.certificate.person_id();
    let pair = keys::dm_pair(*me.certificate.person_id(), peer_id);
    let mut envelopes = Vec::new();
    let mut held = Vec::new();
    // Epoch 1 of each scope arrives classic, epoch 2 hybrid.
    for (scope, sender) in [(space(), &sibling), (text, &sibling), (dm, &peer)] {
        for epoch in [1, 2] {
            let key = keys::random_key()?;
            let commitment = if scope == dm {
                EnvelopeContext::new_dm(SERVER, scope, epoch, &key, pair).commitment
            } else {
                plain(SERVER, (scope, epoch), &key)
            };
            let make = if epoch == 1 { wrap } else { wrap_hybrid };
            envelopes.push(make(SERVER, (scope, epoch), &key, commitment, &me, sender)?);
            held.push(((scope, epoch), key));
        }
    }
    // A hybrid envelope with one byte of its ciphertext changed is rejected.
    let tampered_key = keys::random_key()?;
    let slot = (space(), 3);
    let mut tampered = wrap_hybrid(
        SERVER,
        slot,
        &tampered_key,
        plain(SERVER, slot, &tampered_key),
        &me,
        &sibling,
    )?;
    let mut bytes = crate::auth::decode_bytes(&tampered.envelope)?;
    assert_eq!(bytes.len(), keys::HYBRID_ENVELOPE_LEN);
    bytes[1130] ^= 1;
    tampered.envelope = encode(&bytes);
    envelopes.push(tampered);

    api.devices(&[&me, &sibling, &peer]);
    api.set("POST /v1/keys/reject", vec![(200, "{}".into())]);
    let scopes = [(space(), 3), (text, 2), (dm, 2)];
    api.keys(&[state(&scopes, envelopes)]);
    let pins = HashMap::from([(
        dm.id,
        DmPin::With {
            peer: peer_id,
            anchor: None,
        },
    )]);
    let client = connect(&server, &me, Some(pins), &Verified::default()).await?;
    assert_eq!(opens(), 7);
    for ((scope, epoch), key) in &held {
        assert!(
            client.key(*scope, *epoch) == Some(key),
            "{:?} epoch {epoch}",
            scope.kind
        );
    }
    assert!(client.key(space(), 3).is_none());
    assert_eq!(api.asked("POST /v1/keys/reject"), 1);
    Ok(())
}

#[tokio::test]
async fn a_server_that_keeps_listing_bad_envelopes_cannot_stall_the_sync() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    let (words, me) = DeviceIdentity::create("reader")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let key = keys::random_key()?;
    let good = (space(), 1);
    let valid = wrap_hybrid(SERVER, good, &key, plain(SERVER, good, &key), &me, &sibling)?;
    // A hybrid envelope for epoch 2 with one ciphertext byte changed, under a fresh key.
    let bad = || -> Result<WrappedKey> {
        let key = keys::random_key()?;
        let slot = (space(), 2);
        let mut wrapped =
            wrap_hybrid(SERVER, slot, &key, plain(SERVER, slot, &key), &me, &sibling)?;
        let mut bytes = crate::auth::decode_bytes(&wrapped.envelope)?;
        bytes[1130] ^= 1;
        wrapped.envelope = encode(&bytes);
        Ok(wrapped)
    };
    api.devices(&[&me, &sibling]);
    api.set("POST /v1/keys/reject", vec![(200, "{}".into())]);
    let scopes = [(space(), 2)];

    // The same bad envelope on every fetch: rejected once, then treated as gone.
    api.keys(&[state(&scopes, vec![valid.clone(), bad()?])]);
    let client = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    assert!(client.key(space(), 1) == Some(&key));
    assert!(client.key(space(), 2).is_none());
    assert_eq!(api.asked("POST /v1/keys/reject"), 1);
    assert_eq!(api.asked("GET /v1/keys"), 2);

    // A new bad envelope on every fetch: the sync fetches again at most three times.
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    api.devices(&[&me, &sibling]);
    api.set("POST /v1/keys/reject", vec![(200, "{}".into())]);
    let states: Vec<_> = (0..20)
        .map(|_| Ok(state(&scopes, vec![valid.clone(), bad()?])))
        .collect::<Result<_>>()?;
    api.keys(&states);
    let client = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    assert!(client.key(space(), 1) == Some(&key));
    assert!(client.key(space(), 2).is_none());
    assert_eq!(api.asked("POST /v1/keys/reject"), 4);
    assert_eq!(api.asked("GET /v1/keys"), 4);
    Ok(())
}

/// List `devices`, each with the `pq_id` of its PQ tail when it has one, and answer the
/// batch endpoint with those tails.
fn list_pq(api: &Api, devices: &[(&DeviceIdentity, bool)]) -> Result<()> {
    let mut listed = Vec::new();
    let mut tails = Vec::new();
    for (device, pq) in devices {
        let cert = &device.certificate;
        let mut entry = json!({"person": encode(cert.person_id()),
            "certificate": encode(cert.public_bytes()?)});
        if *pq {
            let tail = device.pq_certificate()?[PUBLIC_CERT_LEN..].to_vec();
            entry["pq_id"] = json!(encode(&Sha256::digest(&tail)[..16]));
            tails.push(
                json!({"device": encode(cert.signing_key().as_bytes()), "pq": encode(&tail)}),
            );
        }
        listed.push(entry);
    }
    api.set(
        "GET /v1/member-devices",
        vec![(200, json!(listed).to_string())],
    );
    api.set(
        "POST /v1/member-devices/pq",
        vec![(200, json!(tails).to_string())],
    );
    Ok(())
}

/// The envelope lengths posted to `POST /v1/keys`, by device, since the last call.
fn posted(api: &Api) -> HashMap<String, usize> {
    let mut bodies = api.bodies.lock().unwrap();
    let posted = (bodies.iter())
        .filter(|(route, _)| route == "POST /v1/keys")
        .map(|(_, body)| {
            let body: Value = serde_json::from_str(body).unwrap();
            let envelope = decode_bytes(body["envelope"].as_str().unwrap()).unwrap();
            (body["device"].as_str().unwrap().to_owned(), envelope.len())
        })
        .collect();
    bodies.clear();
    posted
}

fn id(device: &DeviceIdentity) -> String {
    encode(device.certificate.signing_key().as_bytes())
}

/// The space key at epoch 1, held by `me` from `sibling`, and needed by `waiting`.
fn space_key_needed_by(
    me: &DeviceIdentity,
    sibling: &DeviceIdentity,
    waiting: &[&DeviceIdentity],
) -> Result<KeyState> {
    let key = keys::random_key()?;
    let slot = (space(), 1);
    let held = wrap(SERVER, slot, &key, plain(SERVER, slot, &key), me, sibling)?;
    let mut state = state(&[slot], vec![held]);
    state.pending = (waiting.iter())
        .map(|device| KeyNeed {
            scope: space(),
            epoch: 1,
            device: id(device),
        })
        .collect();
    Ok(state)
}

#[tokio::test]
async fn hybrid_wraps_go_to_each_device_with_a_verified_tail_and_classic_to_the_rest() -> Result<()>
{
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let mut server = api.server(profile.path(), SERVER);
    server.hybrid_wraps = true;
    let (words, me) = DeviceIdentity::create("me")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let (_, new_app) = DeviceIdentity::create("new app")?;
    let (_, old_app) = DeviceIdentity::create("old app")?;
    // One scope, read by a device with a tail and one without.
    list_pq(
        &api,
        &[
            (&me, true),
            (&sibling, true),
            (&new_app, true),
            (&old_app, false),
        ],
    )?;
    api.keys(&[space_key_needed_by(&me, &sibling, &[&new_app, &old_app])?]);
    api.set("POST /v1/keys", vec![(200, "{}".into())]);
    let mut client = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    let sent = posted(&api);
    assert_eq!(sent[&id(&new_app)], keys::HYBRID_ENVELOPE_LEN);
    assert_eq!(sent[&id(&old_app)], keys::CLASSIC_ENVELOPE_LEN);
    assert_eq!(api.asked("POST /v1/member-devices/pq"), 1);
    // The tail is pinned for the whole profile, and cached: unchanged `pq_id`s aren't
    // fetched again.
    let pinned = Sha256::digest(&new_app.pq_certificate()?[PUBLIC_CERT_LEN..]);
    let records = server.revocations.as_ref().unwrap();
    assert_eq!(
        records.pq_pin(new_app.certificate.signing_key().as_bytes())?,
        Some(pinned.into())
    );
    assert_eq!(
        records.pq_pin(old_app.certificate.signing_key().as_bytes())?,
        None
    );
    client.sync().await?;
    assert_eq!(api.asked("POST /v1/member-devices/pq"), 1);

    // Self-addressed envelopes follow the same rule.
    let key = keys::random_key()?;
    let context = EnvelopeContext::new(SERVER, channel(4), 1, &key);
    let own = decode_bytes(&client.wrap_for_self(context, &key)?)?;
    assert_eq!(own.len(), keys::HYBRID_ENVELOPE_LEN);
    Ok(())
}

#[tokio::test]
async fn a_pinned_device_whose_tail_is_stripped_or_changed_gets_no_wrap() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let (words, me) = DeviceIdentity::create("me")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let (_, pinned) = DeviceIdentity::create("pinned")?;
    let (_, other) = DeviceIdentity::create("other")?;
    let device = pinned.certificate.signing_key().to_bytes();
    let tail = pinned.pq_certificate()?;
    let records = super::super::revocations::Revocations::in_profile(profile.path());
    // Pinned on another server in this profile.
    records.pin_pq(
        &[(device, Sha256::digest(&tail[PUBLIC_CERT_LEN..]).into())],
        false,
    )?;

    // This server lists the device without its tail.
    let api = Api::start().await?;
    let mut server = api.server(profile.path(), SERVER);
    server.hybrid_wraps = true;
    list_pq(
        &api,
        &[
            (&me, true),
            (&sibling, true),
            (&pinned, false),
            (&other, false),
        ],
    )?;
    api.keys(&[space_key_needed_by(&me, &sibling, &[&pinned, &other])?]);
    api.set("POST /v1/keys", vec![(200, "{}".into())]);
    let mut client = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    let sent = posted(&api);
    assert!(
        !sent.contains_key(&id(&pinned)),
        "wrapped classic to a pinned device"
    );
    assert_eq!(sent[&id(&other)], keys::CLASSIC_ENVELOPE_LEN);
    // Asked again, it is still refused, without a loop of refetches.
    client.sync().await?;
    assert!(!posted(&api).contains_key(&id(&pinned)));
    drop(client);

    // A different tail, validly signed by that device's key, is refused too.
    records.pin_pq(
        &[(other.certificate.signing_key().to_bytes(), [7; 32])],
        false,
    )?;
    list_pq(
        &api,
        &[
            (&me, true),
            (&sibling, true),
            (&pinned, true),
            (&other, true),
        ],
    )?;
    api.keys(&[space_key_needed_by(&me, &sibling, &[&pinned, &other])?]);
    let client = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    let sent = posted(&api);
    assert_eq!(sent[&id(&pinned)], keys::HYBRID_ENVELOPE_LEN);
    assert!(
        !sent.contains_key(&id(&other)),
        "wrapped to a device whose tail changed"
    );
    drop(client);

    // A server that once took hybrid wraps and now says it doesn't is no old server.
    server.hybrid_wraps = false;
    api.keys(&[space_key_needed_by(&me, &sibling, &[&pinned])?]);
    connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    assert!(posted(&api).is_empty());
    Ok(())
}

#[tokio::test]
async fn an_old_server_stays_classic() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let server = api.server(profile.path(), SERVER);
    assert!(!server.hybrid_wraps);
    let (words, me) = DeviceIdentity::create("me")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let (_, pinned) = DeviceIdentity::create("pinned")?;
    let (_, other) = DeviceIdentity::create("other")?;
    // Even a device pinned elsewhere gets a classic wrap from a server that never took
    // hybrid ones, as it can't store anything else.
    let tail = pinned.pq_certificate()?;
    let records = server.revocations.as_ref().unwrap();
    records.pin_pq(
        &[(
            pinned.certificate.signing_key().to_bytes(),
            Sha256::digest(&tail[PUBLIC_CERT_LEN..]).into(),
        )],
        false,
    )?;
    list_pq(
        &api,
        &[
            (&me, true),
            (&sibling, true),
            (&pinned, true),
            (&other, true),
        ],
    )?;
    api.keys(&[space_key_needed_by(&me, &sibling, &[&pinned, &other])?]);
    api.set("POST /v1/keys", vec![(200, "{}".into())]);
    let client = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    let sent = posted(&api);
    assert_eq!(sent[&id(&pinned)], keys::CLASSIC_ENVELOPE_LEN);
    assert_eq!(sent[&id(&other)], keys::CLASSIC_ENVELOPE_LEN);
    assert_eq!(api.asked("POST /v1/member-devices/pq"), 0);
    let key = keys::random_key()?;
    let context = EnvelopeContext::new(SERVER, channel(4), 1, &key);
    let own = decode_bytes(&client.wrap_for_self(context, &key)?)?;
    assert_eq!(own.len(), keys::CLASSIC_ENVELOPE_LEN);
    Ok(())
}

/// What `device`'s PQ tail is and what the directory lists for it.
fn tail_of(device: &DeviceIdentity) -> Result<(Vec<u8>, String)> {
    let tail = device.pq_certificate()?[PUBLIC_CERT_LEN..].to_vec();
    let pq_id = encode(&Sha256::digest(&tail)[..16]);
    Ok((tail, pq_id))
}

/// A directory entry for `device`, listing `pq_id` if given.
fn entry(device: &DeviceIdentity, pq_id: Option<&str>) -> Result<Value> {
    let cert = &device.certificate;
    let mut entry = json!({"person": encode(cert.person_id()),
        "certificate": encode(cert.public_bytes()?)});
    if let Some(pq_id) = pq_id {
        entry["pq_id"] = json!(pq_id);
    }
    Ok(entry)
}

/// The POST routes asked, other than wraps and tail fetches.
fn other_posts(api: &Api) -> Vec<String> {
    let log = api.log.lock().unwrap();
    (log.iter())
        .filter(|route| route.starts_with("POST "))
        .filter(|route| !["POST /v1/keys", "POST /v1/member-devices/pq"].contains(&route.as_str()))
        .cloned()
        .collect()
}

#[tokio::test]
async fn a_server_hiding_this_devices_own_tail_gets_no_new_epoch_and_the_rest_carries_on()
-> Result<()> {
    // A fresh profile, as for a bot: no pin on disk, yet this device knows its own tail.
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let mut server = api.server(profile.path(), SERVER);
    server.hybrid_wraps = true;
    let (words, me) = DeviceIdentity::create("me")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let (_, peer) = DeviceIdentity::create("peer")?;
    let (_, other) = DeviceIdentity::create("other")?;
    // The server lists this device without its tail.
    list_pq(
        &api,
        &[
            (&me, false),
            (&sibling, true),
            (&peer, true),
            (&other, true),
        ],
    )?;
    let dm = channel(6);
    let peer_id = *peer.certificate.person_id();
    let pair = keys::dm_pair(*me.certificate.person_id(), peer_id);
    // A DM key from the peer this device can't trust yet: it would re-key the DM.
    let dm_key = keys::random_key()?;
    let commitment = EnvelopeContext::new_dm(SERVER, dm, 1, &dm_key, pair).commitment;
    let dm_wrap = wrap(SERVER, (dm, 1), &dm_key, commitment, &me, &peer)?;
    let mut keys_state = space_key_needed_by(&me, &sibling, &[&other])?;
    keys_state.envelopes.push(dm_wrap);
    keys_state.scopes.push(ScopeState {
        scope: dm,
        epoch: 1,
        rotate: false,
        excluded: Excluded::new(),
    });
    // KeyState has no Clone: a copy through JSON.
    api.keys(&[serde_json::from_value(serde_json::to_value(&keys_state)?)?]);
    api.set("POST /v1/keys", vec![(200, "{}".into())]);
    api.catalog(dm, Some(&peer_id));
    let pins = HashMap::from([(
        dm.id,
        DmPin::With {
            peer: peer_id,
            anchor: None,
        },
    )]);
    let mut client = connect(&server, &me, Some(pins), &Verified::default()).await?;
    // Connected, the onward wrap went out, and no DM link or epoch was posted.
    assert_eq!(posted(&api)[&id(&other)], keys::HYBRID_ENVELOPE_LEN);
    assert_eq!(other_posts(&api), Vec::<String>::new());

    // A rotation the server asks for is skipped too, without failing the sync, and the
    // scope stays unusable until it is rotated.
    keys_state.scopes[0].rotate = true;
    api.keys(&[keys_state]);
    client.sync_now().await?;
    assert_eq!(other_posts(&api), Vec::<String>::new());
    assert!(client.current_key(space()).is_err());

    // Something the person asks for fails with the reason instead.
    let error = client.create_dm(&peer_id).await.unwrap_err();
    assert!(error.to_string().contains("post-quantum"), "{error:#}");
    assert_eq!(other_posts(&api), Vec::<String>::new());
    Ok(())
}

#[tokio::test]
async fn creating_a_channel_fails_where_this_devices_own_tail_is_hidden() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let mut server = api.server(profile.path(), SERVER);
    server.hybrid_wraps = true;
    let (words, me) = DeviceIdentity::create("me")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    list_pq(&api, &[(&me, false), (&sibling, true)])?;
    api.keys(&[space_key_needed_by(&me, &sibling, &[])?]);
    let mut client = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    assert!(client.current_key(space()).is_ok());
    let error = (client.create_channel(&[3; 32], "text", b"name", b"").await).unwrap_err();
    assert!(error.to_string().contains("post-quantum"), "{error:#}");
    assert_eq!(other_posts(&api), Vec::<String>::new());

    // Listed with its tail, the same device creates it with a hybrid envelope.
    list_pq(&api, &[(&me, true), (&sibling, true)])?;
    api.set("POST /v1/channels", vec![(200, "{}".into())]);
    client.sync().await?;
    let _ = client.create_channel(&[3; 32], "text", b"name", b"").await;
    let bodies = api.bodies.lock().unwrap();
    let (_, body) = (bodies.iter())
        .find(|(route, _)| route == "POST /v1/channels")
        .context("no channel created")?;
    let body: Value = serde_json::from_str(body)?;
    let envelope = decode_bytes(body["envelope"].as_str().unwrap())?;
    assert_eq!(envelope.len(), keys::HYBRID_ENVELOPE_LEN);
    Ok(())
}

#[tokio::test]
async fn bad_batch_replies_are_ignored_and_a_new_pq_id_is_fetched_again() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let mut server = api.server(profile.path(), SERVER);
    server.hybrid_wraps = true;
    let (words, me) = DeviceIdentity::create("me")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let [pinned, omitted, mismatched, swapped, source] = ["a", "b", "c", "d", "e"]
        .map(|name| DeviceIdentity::create(name).map(|(_, device)| device));
    let (pinned, omitted, mismatched, swapped, source) =
        (pinned?, omitted?, mismatched?, swapped?, source?);
    let records = server.revocations.as_ref().unwrap();
    let (pinned_tail, pinned_id) = tail_of(&pinned)?;
    records.pin_pq(
        &[(
            pinned.certificate.signing_key().to_bytes(),
            Sha256::digest(&pinned_tail).into(),
        )],
        false,
    )?;
    let (mismatched_tail, mismatched_id) = tail_of(&mismatched)?;
    let (source_tail, _) = tail_of(&source)?;
    let listed = |mismatched_pq: &str| -> Result<Value> {
        Ok(json!([
            entry(&me, Some(&tail_of(&me)?.1))?,
            entry(&sibling, None)?,
            entry(&pinned, Some(&pinned_id))?,
            entry(&omitted, Some(&tail_of(&omitted)?.1))?,
            entry(&mismatched, Some(mismatched_pq))?,
            // Listed under the other device's `pq_id`, and served its tail.
            entry(&swapped, Some(&encode(&Sha256::digest(&source_tail)[..16])))?,
        ]))
    };
    api.set(
        "GET /v1/member-devices",
        vec![(200, listed(&encode(&[5; 16]))?.to_string())],
    );
    // The pinned and the omitted device are left out; the mismatched one is served a
    // tail that isn't the listed one; the swapped one another device's tail.
    let reply = json!([
        {"device": id(&mismatched), "pq": encode(&mismatched_tail)},
        {"device": id(&swapped), "pq": encode(&source_tail)},
    ]);
    api.set("POST /v1/member-devices/pq", vec![(200, reply.to_string())]);
    let waiting = [&pinned, &omitted, &mismatched, &swapped];
    api.keys(&[space_key_needed_by(&me, &sibling, &waiting)?]);
    api.set("POST /v1/keys", vec![(200, "{}".into())]);
    let mut client = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    let sent = posted(&api);
    assert!(!sent.contains_key(&id(&pinned)));
    for device in [&omitted, &mismatched, &swapped] {
        assert_eq!(sent[&id(device)], keys::CLASSIC_ENVELOPE_LEN);
        let key = device.certificate.signing_key().as_bytes();
        assert_eq!(records.pq_pin(key)?, None, "pinned a bad tail");
    }
    assert_eq!(api.asked("POST /v1/member-devices/pq"), 1);

    // The directory now lists the mismatched device's real `pq_id`: fetched again.
    api.set(
        "GET /v1/member-devices",
        vec![(200, listed(&mismatched_id)?.to_string())],
    );
    client.sync().await?;
    assert!(api.asked("POST /v1/member-devices/pq") >= 2);
    assert_eq!(posted(&api)[&id(&mismatched)], keys::HYBRID_ENVELOPE_LEN);
    Ok(())
}

#[tokio::test]
async fn tails_come_64_at_a_time_and_a_429_puts_the_wraps_off() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let mut server = api.server(profile.path(), SERVER);
    server.hybrid_wraps = true;
    let (words, me) = DeviceIdentity::create("me")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let many: Vec<_> = (0..keys::PQ_BATCH + 1)
        .map(|n| DeviceIdentity::add_device(&words, &format!("device {n}")))
        .collect::<Result<_, _>>()?;
    let mut listed: Vec<(&DeviceIdentity, bool)> = vec![(&me, true), (&sibling, true)];
    listed.extend(many.iter().map(|device| (device, true)));
    list_pq(&api, &listed)?;
    let tails = api.routes.lock().unwrap()["POST /v1/member-devices/pq"][0].clone();
    api.set(
        "POST /v1/member-devices/pq",
        vec![(429, "{}".into()), tails],
    );
    let waiting: Vec<_> = many.iter().collect();
    api.keys(&[space_key_needed_by(&me, &sibling, &waiting)?]);
    api.set("POST /v1/keys", vec![(200, "{}".into())]);
    let mut client = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    assert!(posted(&api).is_empty());
    assert!(client.wrap_cooldown.is_some());

    // The wait is over: two requests fetch all 65 tails.
    client.wrap_cooldown = Some(std::time::Instant::now());
    client.sync().await?;
    assert_eq!(api.asked("POST /v1/member-devices/pq"), 3);
    let sent = posted(&api);
    assert_eq!(sent.len(), many.len());
    assert!(sent.values().all(|len| *len == keys::HYBRID_ENVELOPE_LEN));
    Ok(())
}

#[tokio::test]
async fn a_damaged_pin_fails_closed() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let mut server = api.server(profile.path(), SERVER);
    server.hybrid_wraps = true;
    let (words, me) = DeviceIdentity::create("me")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let (_, damaged) = DeviceIdentity::create("damaged")?;
    let pins = profile.path().join("revocations").join("pq");
    std::fs::create_dir_all(&pins)?;
    let name: String = (damaged.certificate.signing_key().as_bytes().iter())
        .map(|byte| format!("{byte:02x}"))
        .collect();
    std::fs::write(pins.join(name), [0xff, 0xfe, b'x'].repeat(100))?;
    list_pq(&api, &[(&me, true), (&sibling, true), (&damaged, true)])?;
    api.keys(&[space_key_needed_by(&me, &sibling, &[&damaged])?]);
    api.set("POST /v1/keys", vec![(200, "{}".into())]);
    connect(&server, &me, Some(HashMap::new()), &Verified::default()).await?;
    assert!(posted(&api).is_empty());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_pin_that_cant_be_saved_still_wraps_hybrid() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let profile = tempfile::tempdir()?;
    let api = Api::start().await?;
    let mut server = api.server(profile.path(), SERVER);
    server.hybrid_wraps = true;
    let (words, me) = DeviceIdentity::create("me")?;
    let sibling = DeviceIdentity::add_device(&words, "sibling")?;
    let (_, other) = DeviceIdentity::create("other")?;
    // A full or read-only disk: no pin can be written.
    let pins = profile.path().join("revocations").join("pq");
    std::fs::create_dir_all(&pins)?;
    std::fs::set_permissions(&pins, std::fs::Permissions::from_mode(0o500))?;
    list_pq(&api, &[(&me, true), (&sibling, true), (&other, true)])?;
    api.keys(&[space_key_needed_by(&me, &sibling, &[&other])?]);
    api.set("POST /v1/keys", vec![(200, "{}".into())]);
    let result = connect(&server, &me, Some(HashMap::new()), &Verified::default()).await;
    let pinned = server.revocations.as_ref().unwrap();
    let saved = pinned.pq_pin(other.certificate.signing_key().as_bytes());
    std::fs::set_permissions(&pins, std::fs::Permissions::from_mode(0o700))?;
    result?;
    assert_eq!(saved?, None, "the directory was writable after all");
    assert_eq!(posted(&api)[&id(&other)], keys::HYBRID_ENVELOPE_LEN);
    Ok(())
}
