//! W70: one DM over every server both people share.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use reqwest::{Method, StatusCode};
use rusttalk_core::{
    auth::encode,
    client::{FriendQueue, FriendSignal, KeyClient, MessageBody, Server},
    keys::{self, Scope},
    messages::{KeyLink, VoiceAnswer, VoiceRequest},
};
use serde_json::json;

use super::super::{compose, compose_bytes, pin_dm_as_peer, receive_key, rejected, wait};

const BOTH: &str = "W70 Beryl DM on both servers";
const REPLY: &str = "W70 Iolite DM reply on both servers";
const DOWN: &str = "W70 Spinel DM while server B is down";
const BACK: &str = "W70 Zircon DM after server B came back";
const LEFT: &str = "W70 Topaz DM after leaving server B";
const POKE: &str = "W112 Opal poke";
/// A channel ID that is readable, to look for in what the servers stored.
const ASKED: &str = "W294 Jasper room asked to join!!";

/// One person's two clients, on server A and server B.
pub type Pair<'a, 'b, 'c> = (&'a mut KeyClient<'b>, &'a mut KeyClient<'c>);

fn body(text: &str) -> MessageBody {
    MessageBody {
        text: text.to_owned(),
        ..Default::default()
    }
}

/// Post one message to both replicas with one ID; `false` where a server refused it.
async fn post(sender: Pair<'_, '_, '_>, dms: [Scope; 2], text: &str) -> Result<[bool; 2]> {
    let id = *keys::random_key()?;
    let on_a = sender.0.post_message(&dms[0].id, id, &body(text)).await;
    let on_b = sender.1.post_message(&dms[1].id, id, &body(text)).await;
    Ok([on_a.is_ok(), on_b.is_ok()])
}

/// One replica's history, oldest first: server time, person, ID and text.
async fn history(
    client: &mut KeyClient<'_>,
    dm: Scope,
) -> Result<Vec<(i64, [u8; 32], [u8; 32], String)>> {
    let mut items = Vec::new();
    for record in client.message_page(&dm.id, None, 100).await?.iter().rev() {
        let body = client.open_message(&dm.id, record).await?;
        // Key links are key work, not messages.
        if body.key_link.is_none() {
            items.push((record.at, record.person, record.id, body.text));
        }
    }
    Ok(items)
}

/// What a client shows: both replicas merged by person and ID, by earliest server time.
async fn merged(person: Pair<'_, '_, '_>, dms: [Scope; 2]) -> Result<Vec<String>> {
    let mut all: Vec<(i64, [u8; 32], [u8; 32], String)> = Vec::new();
    let copies = [
        history(person.0, dms[0]).await?,
        history(person.1, dms[1]).await?,
    ];
    for item in copies.into_iter().flatten() {
        match all
            .iter_mut()
            .find(|old| old.1 == item.1 && old.2 == item.2)
        {
            Some(old) => old.0 = old.0.min(item.0),
            None => all.push(item),
        }
    }
    all.sort_by_key(|item| item.0);
    Ok(all.into_iter().map(|item| item.3).collect())
}

/// The DM is pinned to the other person and its current epoch is the pair's, so a
/// message may go there; it can't be pinned to anyone else afterwards.
fn pinned(client: &mut KeyClient<'_>, dm: Scope, other: [u8; 32]) -> Result<()> {
    ensure!(
        client.bind_dm(dm.id, other) && client.dm_private(&dm.id, &other),
        "a DM was not private to the two people"
    );
    let stranger = [0xab; 32];
    ensure!(
        !client.bind_dm(dm.id, stranger) && !client.dm_private(&dm.id, &stranger),
        "a pinned DM was relabelled"
    );
    Ok(())
}

/// Wait until the restarted API answers again.
async fn reachable(server: &Server) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(60), async {
        while server.info().await.is_err() {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .context("waiting for server B to come back")
}

/// Both people share servers A and B. Messages flow over both, keep flowing over A
/// while B's API is stopped, and the merged history converges once B is back.
/// Returns the DM on each server; the API on B was restarted, so reconnect there.
pub async fn replicas(
    project: &str,
    server_b: &Server,
    owner: Pair<'_, '_, '_>,
    peer: Pair<'_, '_, '_>,
) -> Result<[Scope; 2]> {
    let peer_person = *peer.0.identity.certificate.person_id();
    let dm_a = owner.0.create_dm(&peer_person).await?;
    receive_key(peer.0, dm_a, 1).await?;
    let dm_b = owner.1.create_dm(&peer_person).await?;
    receive_key(peer.1, dm_b, 1).await?;
    let dms = [dm_a, dm_b];
    assert_ne!(dm_a.id, dm_b.id);
    let owner_person = *owner.0.identity.certificate.person_id();
    pin_dm_as_peer(peer.0, owner.0, dm_a).await?;
    pin_dm_as_peer(peer.1, owner.1, dm_b).await?;
    pinned(owner.0, dm_a, peer_person)?;
    pinned(owner.1, dm_b, peer_person)?;
    pinned(peer.0, dm_a, owner_person)?;
    pinned(peer.1, dm_b, owner_person)?;
    println!("W70 each DM copy is pinned to the two people and re-keyed for them");

    assert_eq!(
        post((&mut *owner.0, &mut *owner.1), dms, BOTH).await?,
        [true; 2]
    );
    assert_eq!(
        post((&mut *peer.0, &mut *peer.1), dms, REPLY).await?,
        [true; 2]
    );

    compose(project, &["stop", "api"])?;
    assert_eq!(
        post((&mut *owner.0, &mut *owner.1), dms, DOWN).await?,
        [true, false]
    );
    let page = peer.0.message_page(&dm_a.id, None, 1).await?;
    ensure!(
        peer.0.open_message(&dm_a.id, &page[0]).await?.text == DOWN,
        "server A did not carry the DM while server B was down"
    );
    println!("W70 DM kept flowing over server A while server B was down");

    compose(project, &["start", "api"])?;
    reachable(server_b).await?;
    assert_eq!(
        post((&mut *peer.0, &mut *peer.1), dms, BACK).await?,
        [true; 2]
    );
    let source = owner.0.message_page(&dm_a.id, None, 100).await?;
    let target = owner.1.message_page(&dm_b.id, None, 100).await?;
    let inventory = |records: &[rusttalk_core::client::MessageRecord]| {
        records
            .iter()
            .map(|m| (m.id, m.person, m.at))
            .collect::<Vec<_>>()
    };
    let down = source
        .iter()
        .find(|record| record.id == page[0].id)
        .context("missing source record")?;
    let missing = rusttalk_core::client::backfill::missing_dm_ids(
        &inventory(&source),
        &inventory(&target),
        owner_person,
    );
    assert!(missing.contains(&down.id));
    for id in missing {
        if let Some(item) = owner.0.read_dm_copy(&dm_a.id, peer_person, id).await? {
            owner.1.restore_dm_copy(&dm_b.id, item).await?;
        }
    }
    // A retry after losing the acknowledgement must keep the same single copy.
    let item = owner
        .0
        .read_dm_copy(&dm_a.id, peer_person, down.id)
        .await?
        .context("missing backfill body")?;
    let conflict = owner.1.restore_dm_copy(&dm_b.id, item).await.unwrap_err();
    assert_eq!(
        conflict.downcast_ref::<rusttalk_core::client::backfill::Refusal>(),
        Some(&rusttalk_core::client::backfill::Refusal::Record)
    );
    assert!(
        !owner
            .1
            .needs_dm_copy(&dm_b.id, peer_person, down.id)
            .await?
    );
    let restored = peer.1.message(&dm_b.id, &down.id).await?;
    assert!(restored.backfilled && !down.backfilled);
    assert_eq!(restored.at, down.at);
    assert_ne!(restored.envelope, down.envelope);
    assert_eq!(peer.1.open_message(&dm_b.id, &restored).await?.text, DOWN);
    let expected = [BOTH, REPLY, DOWN, BACK];
    let owner_view = merged((&mut *owner.0, &mut *owner.1), dms).await?;
    let peer_view = merged((&mut *peer.0, &mut *peer.1), dms).await?;
    assert_eq!(owner_view, expected);
    assert_eq!(peer_view, owner_view);
    let on_b = history(peer.1, dm_b).await?;
    assert!(
        on_b.iter()
            .map(|item| item.3.as_str())
            .eq([BOTH, REPLY, BACK, DOWN])
    );

    // Server B can't take server A's copy: it is bound to server A and its channel.
    let copy = history(owner.0, dm_a).await?;
    let (_, _, down, _) = (copy.iter().find(|item| item.3 == DOWN)).context("missing DM")?;
    let record = owner.0.message(&dm_a.id, down).await?;
    rejected(
        owner
            .1
            .request(
                Method::POST,
                &format!("/v1/channels/{}/messages", encode(&dm_b.id)),
            )
            .json(&json!({"id": encode(&record.id), "epoch": record.epoch, "envelope": record.envelope}))
            .send()
            .await?,
        StatusCode::BAD_REQUEST,
        "invalid_message",
    )
    .await?;
    println!(
        "W70 merged DM history converged after server B came back, and copies stay bound to their server"
    );
    Ok(dms)
}

/// W71: a friend request and its answer travel as friend messages inside the DM, one
/// ID on both servers. Servers store them like any other DM message.
pub async fn friends(
    owner: Pair<'_, '_, '_>,
    peer: Pair<'_, '_, '_>,
    dms: [Scope; 2],
) -> Result<()> {
    let signal = |friend| MessageBody {
        friend: Some(friend),
        friend_sent: 0,
        key_link: None,
        ..Default::default()
    };
    let request = *keys::random_key()?;
    owner
        .0
        .post_message(&dms[0].id, request, &signal(FriendSignal::Request))
        .await?;
    owner
        .1
        .post_message(&dms[1].id, request, &signal(FriendSignal::Request))
        .await?;
    newest_request(peer.0, dms[0], request).await?;
    newest_request(peer.1, dms[1], request).await?;
    let accept = *keys::random_key()?;
    peer.0
        .post_message(&dms[0].id, accept, &signal(FriendSignal::Accept))
        .await?;
    let page = owner.0.message_page(&dms[0].id, None, 1).await?;
    ensure!(
        owner.0.open_message(&dms[0].id, &page[0]).await?.friend == Some(FriendSignal::Accept),
        "the friend answer did not arrive"
    );
    println!("W71 two bots became friends over their DM, as ordinary encrypted DM messages");
    // A poke is a DM message too: one ID on both servers, its note sealed inside.
    let poke = MessageBody {
        text: POKE.into(),
        poke: true,
        ..Default::default()
    };
    let id = *keys::random_key()?;
    owner.0.post_message(&dms[0].id, id, &poke).await?;
    owner.1.post_message(&dms[1].id, id, &poke).await?;
    newest_poke(peer.0, dms[0], id).await?;
    newest_poke(peer.1, dms[1], id).await?;
    println!("W112 a poke arrived on both servers as an encrypted DM message");
    // A voice request and its answer stay on the channel's server.
    let ask = VoiceRequest::Ask(
        ASKED.as_bytes().try_into()?,
        rusttalk_core::index::now_ms().unwrap() / 1000,
    );
    let request = *keys::random_key()?;
    let message = |voice_request| MessageBody {
        voice_request: Some(voice_request),
        ..Default::default()
    };
    (owner.0.post_message(&dms[0].id, request, &message(ask))).await?;
    newest_voice_request(peer.0, dms[0], ask).await?;
    let answer = VoiceRequest::Answer(request, VoiceAnswer::Later);
    let id = *keys::random_key()?;
    (peer.0.post_message(&dms[0].id, id, &message(answer))).await?;
    newest_voice_request(owner.0, dms[0], answer).await?;
    println!("W294 a voice request and its answer arrived as encrypted DM messages");
    Ok(())
}

/// A friend request across a re-key whose envelope comes late (#753): the other
/// person announces and starts a new DM epoch but wraps it for the sender only
/// later. The send in the old epoch gets a 409; without the new key it can't go,
/// so the app keeps it waiting. Once the envelope is there, the new epoch is
/// trusted (its key link) and the same request goes and arrives as one.
pub async fn late_key(
    server: &Server,
    owner: &mut KeyClient<'_>,
    peer: &mut KeyClient<'_>,
    dm: Scope,
) -> Result<()> {
    let (me, them) = (
        *owner.identity.certificate.person_id(),
        *peer.identity.certificate.person_id(),
    );
    owner.sync().await?;
    peer.sync().await?;
    let (epoch, _) = owner.current_key(dm)?;
    ensure!(
        peer.current_key(dm)?.0 == epoch,
        "the two people were on different DM epochs"
    );
    // The peer's side: a key link in the old epoch, then the new epoch with only its
    // own envelope, as when it went offline before wrapping for the owner.
    let next = epoch + 1;
    let key = keys::random_key()?;
    let context = keys::EnvelopeContext::new_dm(
        server.known_server().server_id,
        dm,
        next,
        &key,
        keys::dm_pair(them, me),
    );
    let link = MessageBody {
        key_link: Some(KeyLink {
            epoch: next,
            commitment: context.commitment,
        }),
        ..Default::default()
    };
    peer.post_message(&dm.id, *keys::random_key()?, &link)
        .await?;
    let envelope = context.wrap(&key, &peer.identity.certificate, peer.identity)?;
    let reply = peer
        .request(Method::POST, "/v1/keys/epochs")
        .json(&json!({
            "scope": dm,
            "epoch": next,
            "commitment": encode(&context.commitment),
            "envelope": encode(&envelope),
        }))
        .send()
        .await?;
    ensure!(
        reply.status() == StatusCode::CREATED,
        "starting the new DM epoch failed: {}",
        reply.status()
    );
    // The owner's side: the request in the old epoch is refused with a 409.
    let request = *keys::random_key()?;
    let body = MessageBody {
        friend: Some(FriendSignal::Request),
        friend_sent: 1,
        ..Default::default()
    };
    let refused = owner.post_message(&dm.id, request, &body).await;
    ensure!(
        refused
            .as_ref()
            .err()
            .and_then(|error| error.downcast_ref::<reqwest::Error>())
            .and_then(reqwest::Error::status)
            == Some(StatusCode::CONFLICT),
        "a message in a DM epoch that just ended was not refused with a 409"
    );
    // Its key is late: after syncing there is still nothing to send with.
    owner.sync().await?;
    ensure!(
        owner.current_key(dm).is_err(),
        "the owner held a DM key nobody wrapped for it"
    );
    ensure!(
        owner.post_message(&dm.id, request, &body).await.is_err(),
        "a message went out without the DM's current key"
    );
    // The app keeps the refused request in its friend queue until the key comes.
    let mut queue = FriendQueue::new();
    queue.park(dm.id, them, request, None);
    owner.sync().await?;
    ensure!(
        queue
            .due(std::time::Instant::now(), |_| owner.current_key(dm).is_ok())
            .is_empty(),
        "the request went out without the late DM key"
    );
    // The peer comes back and wraps; the owner gets the key and trusts the epoch.
    peer.sync().await?;
    wait::until(
        owner,
        "the late DM key",
        async |client| Ok(client.current_key(dm).is_ok_and(|(at, _)| at >= next)),
        |_| false,
    )
    .await?;
    // The same check as the app's after a 409 (`dm_safe`): an epoch still in its
    // recovery wait is tried at once, which finds the key link.
    if !owner.dm_private(&dm.id, &them) {
        owner.rekey_now();
        owner.sync().await?;
    }
    ensure!(
        owner.dm_private(&dm.id, &them),
        "the re-keyed DM was not private to the two people"
    );
    // Repeated key events make the real queue ready once: exactly one copy goes.
    let mut delivered = 0;
    for _ in 0..5 {
        owner.sync().await?;
        let keyed = owner.current_key(dm).is_ok();
        for id in queue.due(std::time::Instant::now(), |_| keyed) {
            owner.post_message(&dm.id, id, &body).await?;
            delivered += 1;
        }
    }
    ensure!(
        delivered == 1,
        "the queued request went out {delivered} times"
    );
    peer.sync().await?;
    newest_request(peer, dm, request).await?;
    let copies = peer.message_page(&dm.id, None, 100).await?;
    ensure!(
        copies.iter().filter(|record| record.id == request).count() == 1,
        "the friend request arrived more than once"
    );
    println!("W753 a friend request refused with a 409 went out once the late DM key came");
    Ok(())
}

/// The newest message in a DM is this voice request or answer.
async fn newest_voice_request(
    client: &mut KeyClient<'_>,
    dm: Scope,
    expected: VoiceRequest,
) -> Result<()> {
    let page = client.message_page(&dm.id, None, 1).await?;
    let body = client.open_message(&dm.id, &page[0]).await?;
    ensure!(
        body.voice_request == Some(expected),
        "the voice request did not arrive as one"
    );
    Ok(())
}

/// The newest message in a DM is this poke, with its note.
async fn newest_poke(client: &mut KeyClient<'_>, dm: Scope, id: [u8; 32]) -> Result<()> {
    let page = client.message_page(&dm.id, None, 1).await?;
    let body = client.open_message(&dm.id, &page[0]).await?;
    ensure!(
        page[0].id == id && body.poke && body.text == POKE,
        "the poke did not arrive as one on both servers"
    );
    Ok(())
}

/// The newest message in a DM is this friend request, with no text.
async fn newest_request(client: &mut KeyClient<'_>, dm: Scope, id: [u8; 32]) -> Result<()> {
    let page = client.message_page(&dm.id, None, 1).await?;
    let body = client.open_message(&dm.id, &page[0]).await?;
    ensure!(
        page[0].id == id && body.friend == Some(FriendSignal::Request),
        "the friend request did not arrive as one on both servers"
    );
    ensure!(body.text.is_empty(), "a friend request carried text");
    Ok(())
}

/// After the peer left server B, the DM still works over server A. Neither server
/// stored or logged any DM text.
pub async fn after_leaving(
    projects: [&str; 2],
    owner: Pair<'_, '_, '_>,
    peer_a: &mut KeyClient<'_>,
    dms: [Scope; 2],
) -> Result<()> {
    let catalog = owner.1.catalog().await?;
    ensure!(
        catalog
            .channels
            .iter()
            .all(|channel| channel.id != dms[1].id),
        "server B kept the DM after the peer left"
    );
    assert_eq!(
        post((&mut *owner.0, &mut *owner.1), dms, LEFT).await?,
        [true, false]
    );
    let page = peer_a.message_page(&dms[0].id, None, 1).await?;
    receive_key(peer_a, dms[0], page[0].epoch).await?;
    ensure!(
        peer_a.open_message(&dms[0].id, &page[0]).await?.text == LEFT,
        "server A did not carry the DM after the peer left server B"
    );
    println!("W70 DM kept working over server A after the peer left server B");
    for project in projects {
        let dump = "cat /data/rusttalk.sqlite3 /data/rusttalk.sqlite3-wal";
        let raw = compose_bytes(project, &["exec", "-T", "api", "sh", "-ec", dump])?;
        let logs = compose_bytes(project, &["logs", "--no-color"])?;
        for bytes in [raw, logs] {
            for text in [BOTH, REPLY, DOWN, BACK, LEFT, POKE, ASKED] {
                let encoded = encode(text.as_bytes());
                for needle in [text.as_bytes(), encoded.as_bytes()] {
                    ensure!(
                        !bytes.windows(needle.len()).any(|window| window == needle),
                        "DM plaintext leaked on {project}"
                    );
                }
            }
        }
    }
    println!("W70 neither server's database, WAL or logs held DM text");
    Ok(())
}
