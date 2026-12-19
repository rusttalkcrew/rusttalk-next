use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
};
use rusttalk_core::{
    auth::{decode, decode_bytes, encode},
    identity::{DeviceCertificate, PQ_CERT_LEN, PUBLIC_CERT_LEN, PersonId, PqCertificate},
    keys::{
        CLASSIC_ENVELOPE_LEN, EnvelopeContext, Event, Excluded, HYBRID_ENVELOPE_LEN, KeyNeed,
        KeyState, Kind, MAX_INLINE_EVENT_BYTES, MemberDevice, MemberProfile, PQ_BATCH, PqRequest,
        PqTail, Scope, ScopeState, WrappedKey,
    },
};
use serde::Deserialize;
use sqlx::{FromRow, SqliteConnection, query, query_as, query_scalar};

use crate::{
    ApiError, ApiResult, App, Change,
    auth::{Actor, authenticate, authenticate_read},
    payload,
    store::hash,
};

/// Body limit for routes that carry a key envelope: a new channel can hold two encrypted
/// names and a 1,233-byte hybrid envelope.
pub const ENVELOPE_BODY_LIMIT: usize = 8192;

pub fn space(app: &App) -> Scope {
    Scope {
        kind: Kind::Space,
        id: app.key.verifying_key().to_bytes(),
    }
}

/// A device's person, v2 certificate and PQ tail, if it has one.
type DeviceRow = (Vec<u8>, Vec<u8>, Option<Vec<u8>>);

pub async fn devices(
    State(app): State<App>,
    headers: HeaderMap,
) -> ApiResult<Json<Vec<MemberDevice>>> {
    let (mut tx, _) = authenticate_read(&app, &headers).await?;
    let rows: Vec<DeviceRow> = query_as(
        "SELECT person_id, certificate, pq FROM member_devices ORDER BY person_id, device_id",
    )
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(
        rows.into_iter()
            .map(|(person, certificate, pq)| MemberDevice {
                person: encode(&person),
                certificate: encode(&certificate),
                pq_id: pq.map(|tail| encode(&hash(&tail)[..16])),
            })
            .collect(),
    ))
}

/// The PQ tails of up to 64 devices. Devices without one, or unknown here, are left out.
pub async fn pq_tails(
    State(app): State<App>,
    headers: HeaderMap,
    body: Result<Json<PqRequest>, JsonRejection>,
) -> ApiResult<Json<Vec<PqTail>>> {
    let PqRequest { devices } = payload(body)?;
    if devices.len() > PQ_BATCH {
        return Err(ApiError::bad_request("too_many_devices"));
    }
    let devices = devices
        .iter()
        .map(|device| decode::<32>(device))
        .collect::<Result<Vec<_>, _>>()?;
    let (mut tx, _) = authenticate_read(&app, &headers).await?;
    let mut tails = Vec::new();
    for device in devices {
        let pq: Option<Vec<u8>> =
            query_scalar("SELECT pq FROM member_devices WHERE device_id = ? AND pq IS NOT NULL")
                .bind(device.as_slice())
                .fetch_optional(&mut *tx)
                .await?;
        if let Some(pq) = pq {
            tails.push(PqTail {
                device: encode(&device),
                pq: encode(&pq),
            });
        }
    }
    tx.commit().await?;
    Ok(Json(tails))
}

/// Check a device's PQ tail: the device must have signed it over its own v2 certificate,
/// and its X-Wing key must pass the encapsulation key check.
pub fn checked_pq(cert: &DeviceCertificate, tail: &str) -> ApiResult<Vec<u8>> {
    let tail = decode_bytes(tail)?;
    let certificate = cert
        .public_bytes()
        .map_err(|_| ApiError::bad_request("invalid_certificate"))?;
    if tail.len() != PQ_CERT_LEN - PUBLIC_CERT_LEN {
        return Err(ApiError::bad_request("invalid_pq"));
    }
    PqCertificate::verify(*cert.person_id(), &[certificate, &tail].concat())
        .map_err(|_| ApiError::bad_request("invalid_pq"))?;
    Ok(tail)
}

/// Store a registered device's checked PQ tail. It is set once: sending the same tail
/// again is fine, a different one is refused. Returns whether it was newly stored.
pub async fn store_pq(db: &mut SqliteConnection, device: &[u8], tail: &[u8]) -> ApiResult<bool> {
    let stored = query("UPDATE member_devices SET pq = ? WHERE device_id = ? AND pq IS NULL")
        .bind(tail)
        .bind(device)
        .execute(&mut *db)
        .await?
        .rows_affected();
    if stored != 0 {
        return Ok(true);
    }
    let same: bool = query_scalar("SELECT pq = ? FROM member_devices WHERE device_id = ?")
        .bind(tail)
        .bind(device)
        .fetch_one(db)
        .await?;
    if same {
        Ok(false)
    } else {
        Err(conflict("device_pq_changed"))
    }
}

pub async fn register_device(
    db: &mut SqliteConnection,
    cert: &DeviceCertificate,
) -> ApiResult<bool> {
    let device = cert.signing_key().as_bytes().as_slice();
    let certificate = cert
        .public_bytes()
        .map_err(|_| ApiError::bad_request("invalid_certificate"))?;
    let registered: Option<(Vec<u8>, Vec<u8>)> =
        query_as("SELECT person_id, certificate FROM member_devices WHERE device_id = ?")
            .bind(device)
            .fetch_optional(&mut *db)
            .await?;
    if let Some((person, stored)) = registered {
        if person.as_slice() != cert.person_id() || stored.as_slice() != certificate {
            return Err(conflict("device_certificate_changed"));
        }
        return Ok(false);
    }
    let devices: i64 = query_scalar("SELECT COUNT(*) FROM member_devices WHERE person_id = ?")
        .bind(cert.person_id().as_slice())
        .fetch_one(&mut *db)
        .await?;
    if devices >= 10 {
        return Err(conflict("device_limit"));
    }
    query("INSERT INTO member_devices (device_id, person_id, certificate) VALUES (?, ?, ?)")
        .bind(device)
        .bind(cert.person_id().as_slice())
        .bind(certificate)
        .execute(db)
        .await?;
    Ok(true)
}

pub async fn readable_channels(db: &mut SqliteConnection, person: &[u8]) -> ApiResult<Vec<String>> {
    Ok(
        query_scalar("SELECT channel_id FROM channel_readers WHERE person_id = ?")
            .bind(person)
            .fetch_all(db)
            .await?,
    )
}

pub async fn lost_channels(
    db: &mut SqliteConnection,
    person: &[u8],
    before: Vec<String>,
) -> ApiResult<()> {
    let after = readable_channels(db, person).await?;
    for id in before {
        if !after.contains(&id) {
            mark(db, &id).await?;
        }
    }
    Ok(())
}

pub async fn member_removed(app: &App, db: &mut SqliteConnection, person: &[u8]) -> ApiResult<()> {
    let channels = readable_channels(db, person).await?;
    mark(db, &encode(&space(app).id)).await?;
    for id in channels {
        mark(db, &id).await?;
    }
    Ok(())
}

pub async fn mark(db: &mut SqliteConnection, id: &str) -> ApiResult<()> {
    query(
        "UPDATE key_scopes SET rotate = TRUE WHERE id = ?
           AND EXISTS (SELECT 1 FROM key_epochs WHERE scope_id = ?)",
    )
    .bind(id)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// How long before the server asks a scope again to rotate for post-quantum wraps.
const PQ_ROTATION_RETRY: i64 = 7 * 24 * 60 * 60;

/// Scopes where every reader device has a PQ tail but the current epoch still holds a classic
/// (144-byte) envelope, not already flagged and not asked within the week. A `WHERE` clause on
/// `key_scopes` binding ?1 now, ?2 `PQ_ROTATION_RETRY` and ?3 the classic length.
const PQ_ROTATION_DUE: &str = "NOT rotate AND (pq_rotated_at IS NULL OR pq_rotated_at <= ?1 - ?2)
    AND EXISTS (SELECT 1 FROM key_envelopes e
        WHERE e.scope_id = key_scopes.id AND length(e.envelope) = ?3
          AND e.epoch = (SELECT MAX(epoch) FROM key_epochs WHERE scope_id = key_scopes.id))
    AND EXISTS (SELECT 1 FROM scope_readers r JOIN member_devices d ON d.person_id = r.person_id
        WHERE r.scope_id = key_scopes.id)
    AND NOT EXISTS (SELECT 1 FROM scope_readers r JOIN member_devices d ON d.person_id = r.person_id
        WHERE r.scope_id = key_scopes.id AND d.pq IS NULL)";

/// Whether any scope is due a post-quantum rotation; a plain read, so the hourly check takes
/// the writer only when there is something to flag.
pub async fn pq_rotation_due(db: &mut SqliteConnection, now: i64) -> ApiResult<bool> {
    Ok(query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS(SELECT 1 FROM key_scopes WHERE {PQ_ROTATION_DUE})"
    )))
    .bind(now)
    .bind(PQ_ROTATION_RETRY)
    .bind(CLASSIC_ENVELOPE_LEN as i64)
    .fetch_one(db)
    .await?)
}

/// Ask for a new key in the scopes due one, so quiet channels drop their classic wraps too.
/// An older app may take the turn and wrap classic again, so a scope is asked at most once a
/// week. Returns how many scopes were asked.
pub async fn request_pq_rotations(db: &mut SqliteConnection, now: i64) -> ApiResult<u64> {
    Ok(query(sqlx::AssertSqlSafe(format!(
        "UPDATE key_scopes SET rotate = TRUE, pq_rotated_at = ?1 WHERE {PQ_ROTATION_DUE}"
    )))
    .bind(now)
    .bind(PQ_ROTATION_RETRY)
    .bind(CLASSIC_ENVELOPE_LEN as i64)
    .execute(db)
    .await?
    .rows_affected())
}

#[derive(FromRow)]
struct EpochRow {
    excluded: String,
    id: String,
    kind: String,
    epoch: i64,
    rotate: bool,
}

fn scope(id: &str, kind: &str) -> ApiResult<Scope> {
    Ok(Scope {
        id: decode(id)?,
        kind: if kind == "space" {
            Kind::Space
        } else {
            Kind::Channel
        },
    })
}

pub async fn scopes(db: &mut SqliteConnection, actor: &Actor) -> ApiResult<Vec<ScopeState>> {
    let rows: Vec<EpochRow> = query_as(
        "SELECT k.id, k.kind, COALESCE(MAX(e.epoch), 0) AS epoch, k.rotate, COALESCE((SELECT excluded FROM key_epochs WHERE scope_id=k.id ORDER BY epoch DESC LIMIT 1), '[]') AS excluded
         FROM scope_readers r JOIN key_scopes k ON r.scope_id = k.id
         LEFT JOIN key_epochs e ON k.id = e.scope_id
         WHERE r.person_id = ? GROUP BY k.id, k.kind, k.rotate ORDER BY k.id",
    )
    .bind(actor.person.as_slice())
    .fetch_all(db)
    .await?;
    rows.into_iter()
        .map(|row| {
            Ok(ScopeState {
                scope: scope(&row.id, &row.kind)?,
                epoch: row.epoch,
                rotate: row.rotate,
                excluded: exclusions(&row.excluded)?,
            })
        })
        .collect()
}

#[derive(FromRow)]
struct NeedRow {
    scope_id: String,
    kind: String,
    epoch: i64,
    device_id: Vec<u8>,
}

/// Key envelopes the actor's scopes still lack, in no particular order: sorting in SQL made
/// SQLite scan every scope's epochs, including everyone's DMs.
pub async fn pending(db: &mut SqliteConnection, actor: &Actor) -> ApiResult<Vec<KeyNeed>> {
    needs(pending_rows(db, actor).await?)
}

async fn pending_rows(db: &mut SqliteConnection, actor: &Actor) -> ApiResult<Vec<NeedRow>> {
    Ok(query_as(
        "SELECT e.scope_id, k.kind, e.epoch, d.device_id
         FROM scope_readers a JOIN key_scopes k ON a.scope_id = k.id
         JOIN key_epochs e ON a.scope_id = e.scope_id
         JOIN scope_readers r ON a.scope_id = r.scope_id
         JOIN member_devices d ON r.person_id = d.person_id
         WHERE a.person_id = ?
           AND NOT EXISTS (SELECT 1 FROM key_envelope_rejections x
               WHERE x.scope_id = e.scope_id AND x.epoch = e.epoch
                 AND x.recipient_device = d.device_id AND x.sender_person = a.person_id)
           AND NOT EXISTS (SELECT 1 FROM key_envelopes v
               JOIN member_devices s ON s.device_id = v.sender_device
               WHERE v.scope_id = e.scope_id AND v.epoch = e.epoch AND v.recipient_device = d.device_id)",
    ).bind(actor.person.as_slice()).fetch_all(db).await?)
}

fn needs(rows: Vec<NeedRow>) -> ApiResult<Vec<KeyNeed>> {
    rows.into_iter()
        .map(|row| {
            Ok(KeyNeed {
                scope: scope(&row.scope_id, &row.kind)?,
                epoch: row.epoch,
                device: encode(&row.device_id),
            })
        })
        .collect()
}

#[derive(FromRow)]
struct EnvelopeRow {
    excluded: String,
    id: String,
    kind: String,
    epoch: i64,
    sender_device: Vec<u8>,
    commitment: Vec<u8>,
    envelope: Vec<u8>,
}

fn exclusions(json: &str) -> ApiResult<Excluded> {
    serde_json::from_str(json).map_err(|_| ApiError::internal("invalid_stored_exclusions"))
}

fn stored_commitment(bytes: Vec<u8>) -> ApiResult<[u8; 32]> {
    bytes
        .try_into()
        .map_err(|_| ApiError::internal("invalid_stored_commitment"))
}

pub async fn state(State(app): State<App>, headers: HeaderMap) -> ApiResult<Json<KeyState>> {
    let (mut tx, actor) = authenticate_read(&app, &headers).await?;
    let rows: Vec<EnvelopeRow> = query_as(
        "SELECT k.id, k.kind, e.epoch, e.sender_device, v.commitment, v.excluded, e.envelope FROM key_envelopes e
         JOIN key_epochs v ON v.scope_id = e.scope_id AND v.epoch = e.epoch
         JOIN scope_readers r ON r.scope_id = e.scope_id JOIN key_scopes k ON k.id = e.scope_id
         JOIN member_devices s ON s.device_id = e.sender_device
         WHERE r.person_id = ? AND e.recipient_device = ? ORDER BY k.id, e.epoch",
    )
    .bind(actor.person.as_slice())
    .bind(&actor.device)
    .fetch_all(&mut *tx)
    .await?;
    let envelopes = rows
        .into_iter()
        .map(|row| {
            Ok(WrappedKey {
                need: KeyNeed {
                    scope: scope(&row.id, &row.kind)?,
                    epoch: row.epoch,
                    device: encode(&actor.device),
                },
                sender: encode(&row.sender_device),
                commitment: stored_commitment(row.commitment)?,
                envelope: encode(&row.envelope),
                excluded: exclusions(&row.excluded)?,
            })
        })
        .collect::<ApiResult<_>>()?;
    let records = served_revocations(&mut tx, &actor.person).await?;
    let state = KeyState {
        supports_exclusions: true,
        revocations: records
            .into_iter()
            .map(|(person, record)| (encode(&person), encode(&record)))
            .collect(),
        scopes: scopes(&mut tx, &actor).await?,
        envelopes,
        pending: {
            // Older apps got these ordered by scope, epoch and device. SQLite compares the TEXT
            // scope ID and the BLOB device ID bytewise, as Rust's String and Vec<u8> do.
            let mut rows = pending_rows(&mut tx, &actor).await?;
            rows.sort_unstable_by(|a, b| {
                (&a.scope_id, a.epoch, &a.device_id).cmp(&(&b.scope_id, b.epoch, &b.device_id))
            });
            needs(rows)?
        },
    };
    tx.commit().await?;
    Ok(Json(state))
}

/// Older apps reject a reply above 4,096 records, and any root key can sign removals for
/// made-up device keys. Removals of devices registered elsewhere must still reach members, so
/// the reader's own come first, then devices this server knew, then the rest.
async fn served_revocations(
    db: &mut SqliteConnection,
    reader: &[u8; 32],
) -> ApiResult<Vec<(Vec<u8>, Vec<u8>)>> {
    Ok(query_as(
        "SELECT r.person_id, r.record FROM revocations r JOIN members m ON m.person_id = r.person_id
         ORDER BY r.person_id = ?1 DESC,
             r.was_registered OR EXISTS (SELECT 1 FROM message_senders s
                 WHERE s.device_id = r.device_id AND s.person_id = r.person_id) DESC
         LIMIT 4096",
    )
    .bind(reader.as_slice())
    .fetch_all(db)
    .await?)
}

#[derive(Deserialize)]
pub struct Upload {
    #[serde(flatten)]
    need: KeyNeed,
    envelope: String,
}

pub fn conflict(code: &'static str) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, code)
}

pub async fn space_epoch(db: &mut SqliteConnection, app: &App) -> ApiResult<i64> {
    let (epoch, rotate): (i64, bool) = query_as(
        "SELECT COALESCE(MAX(e.epoch), 0), COALESCE(k.rotate, FALSE)
         FROM key_scopes k LEFT JOIN key_epochs e ON k.id = e.scope_id WHERE k.id = ?
         GROUP BY k.rotate",
    )
    .bind(encode(&space(app).id))
    .fetch_optional(db)
    .await?
    .unwrap_or_default();
    if epoch == 0 || rotate {
        Err(conflict("space_key_unavailable"))
    } else {
        Ok(epoch)
    }
}

pub async fn init_space(db: &mut SqliteConnection, id: &[u8; 32]) -> ApiResult<()> {
    query("INSERT INTO key_scopes (id, kind) VALUES (?, 'space') ON CONFLICT (id) DO NOTHING")
        .bind(encode(id))
        .execute(db)
        .await?;
    Ok(())
}

pub async fn read_epoch(
    db: &mut SqliteConnection,
    actor: &Actor,
    scope: Scope,
) -> ApiResult<(i64, bool)> {
    let id = encode(&scope.id);
    let kind = match scope.kind {
        Kind::Space => "space",
        Kind::Channel => "channel",
    };
    query_as(
        "SELECT COALESCE(MAX(e.epoch), 0), k.rotate
         FROM scope_readers r JOIN key_scopes k ON r.scope_id = k.id
         LEFT JOIN key_epochs e ON k.id = e.scope_id
         WHERE k.id = ? AND k.kind = ? AND r.person_id = ? GROUP BY k.rotate",
    )
    .bind(&id)
    .bind(kind)
    .bind(actor.person.as_slice())
    .fetch_optional(db)
    .await?
    .ok_or(ApiError::forbidden("scope_read_denied"))
}

async fn checked_envelope(
    db: &mut SqliteConnection,
    actor: &Actor,
    context: EnvelopeContext,
    device: &[u8; 32],
    envelope: &str,
) -> ApiResult<Vec<u8>> {
    let stored: Vec<u8> = query_scalar(
        "SELECT certificate FROM member_devices
            WHERE device_id = ? AND person_id = ?",
    )
    .bind(&actor.device)
    .bind(actor.person.as_slice())
    .fetch_optional(&mut *db)
    .await?
    .ok_or(ApiError::forbidden("device_certificate_required"))?;
    let sender = DeviceCertificate::verify_public(actor.person, &stored)
        .map_err(|_| ApiError::internal("invalid_stored_certificate"))?;
    let bytes = decode_bytes(envelope)?;
    match bytes.len() {
        CLASSIC_ENVELOPE_LEN => {}
        // Only a device that published its X-Wing key could open a hybrid envelope.
        HYBRID_ENVELOPE_LEN => {
            let has_pq: bool = query_scalar(
                "SELECT EXISTS(SELECT 1 FROM member_devices WHERE device_id = ? AND pq IS NOT NULL)",
            )
            .bind(device.as_slice())
            .fetch_one(&mut *db)
            .await?;
            if !has_pq {
                return Err(ApiError::bad_request("invalid_envelope"));
            }
        }
        _ => return Err(ApiError::bad_request("invalid_envelope")),
    }
    context
        .verify(device, &sender, &bytes)
        .map_err(|_| ApiError::bad_request("invalid_envelope"))?;
    Ok(bytes)
}

pub async fn start_channel(
    db: &mut SqliteConnection,
    app: &App,
    actor: &Actor,
    scope: Scope,
    commitment: [u8; 32],
    envelope: &str,
) -> ApiResult<()> {
    let id = encode(&scope.id);
    query("INSERT INTO key_scopes (id, kind, channel_id) VALUES (?, 'channel', ?)")
        .bind(&id)
        .bind(&id)
        .execute(&mut *db)
        .await?;
    let context = EnvelopeContext {
        server_id: space(app).id,
        scope,
        epoch: 1,
        commitment,
    };
    start_epoch(db, actor, context, envelope, &Rotation::default()).await?;
    Ok(())
}

#[derive(Default, Deserialize)]
struct Rotation {
    #[serde(default)]
    excluded: Excluded,
    #[serde(default)]
    revocations: Vec<(String, String)>,
}

/// Only a root-signed removal for a reader can authorize an unscheduled epoch.
/// Existing exclusions survive later rotations, including permission changes.
async fn check_rotation(
    db: &mut SqliteConnection,
    scope: Scope,
    current: i64,
    rotation: &Rotation,
) -> ApiResult<bool> {
    let id = encode(&scope.id);
    let previous: Option<String> =
        query_scalar("SELECT excluded FROM key_epochs WHERE scope_id = ? AND epoch = ?")
            .bind(&id)
            .bind(current)
            .fetch_optional(&mut *db)
            .await?;
    let mut expected = exclusions(previous.as_deref().unwrap_or("[]"))?;
    let before = expected.len();
    if rotation.excluded.len() > 4096 {
        return Err(conflict("revocation_limit"));
    }
    if rotation.revocations.len() > 4096 {
        return Err(ApiError::bad_request("invalid_revocation"));
    }
    if !expected.is_subset(&rotation.excluded) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "epoch_exclusions_required",
        ));
    }
    if rotation.excluded == expected {
        return Ok(false);
    }
    if rotation.revocations.len() != rotation.excluded.len().saturating_sub(before) {
        return Err(conflict("epoch_changed"));
    }
    for (owner, signed) in &rotation.revocations {
        let owner = decode::<32>(owner)?;
        let record = rusttalk_core::identity::Revocation::verify(owner, &decode_bytes(signed)?)
            .map_err(|_| ApiError::bad_request("invalid_revocation"))?;
        let reader: bool = query_scalar(
            "SELECT EXISTS(SELECT 1 FROM scope_readers WHERE scope_id=? AND person_id=?)",
        )
        .bind(&id)
        .bind(owner.as_slice())
        .fetch_one(&mut *db)
        .await?;
        if !reader {
            return Err(ApiError::forbidden("recipient_read_denied"));
        }
        let registered: bool = query_scalar(
            "SELECT EXISTS(SELECT 1 FROM member_devices WHERE person_id=?1 AND device_id=?2
             UNION ALL SELECT 1 FROM message_senders WHERE person_id=?1 AND device_id=?2
             UNION ALL SELECT 1 FROM revocations WHERE person_id=?1 AND device_id=?2 AND was_registered)",
        ).bind(owner.as_slice()).bind(record.device_signing_key().as_slice()).fetch_one(&mut *db).await?;
        if !registered {
            return Err(ApiError::bad_request("unknown_removed_device"));
        }
        expected.insert(rusttalk_core::keys::exclusion_id(
            &owner,
            record.device_signing_key(),
        ));
    }
    // One root cannot spend other members' slots by naming their public device keys.
    let mut counts = std::collections::HashMap::new();
    for device in &expected {
        let owner = device
            .split_once('.')
            .ok_or(ApiError::bad_request("invalid_revocation"))?
            .0;
        let count = counts.entry(owner).or_insert(0);
        *count += 1;
        if *count > rusttalk_core::identity::REVOCATIONS_PER_PERSON {
            return Err(conflict("revocation_limit"));
        }
    }
    if expected != rotation.excluded {
        return Err(conflict("epoch_changed"));
    }
    Ok(expected.len() > before)
}

async fn start_epoch(
    db: &mut SqliteConnection,
    actor: &Actor,
    context: EnvelopeContext,
    envelope: &str,
    rotation: &Rotation,
) -> ApiResult<Option<[PersonId; 2]>> {
    let EnvelopeContext {
        scope,
        epoch,
        commitment,
        ..
    } = context;
    let (current, rotate) = read_epoch(db, actor, scope).await?;
    if current.checked_add(1) != Some(epoch) {
        return Err(conflict("epoch_changed"));
    }
    // read_epoch already checked that the actor reads this scope, so for a DM they are one of its two people.
    let dm: Option<(Vec<u8>, Vec<u8>)> = if scope.kind == Kind::Channel {
        query_as("SELECT dm_first, dm_second FROM channels WHERE id = ? AND kind = 'dm'")
            .bind(encode(&scope.id))
            .fetch_optional(&mut *db)
            .await?
    } else {
        None
    };
    let dm = dm
        .map(|(first, second)| Ok::<_, ApiError>([person(first)?, person(second)?]))
        .transpose()?;
    if rotation
        .excluded
        .contains(&rusttalk_core::keys::exclusion_id(
            &actor.person,
            &actor.device,
        ))
    {
        return Err(ApiError::forbidden("device_revoked"));
    }
    let removing = check_rotation(db, scope, current, rotation).await?;
    if !may_start_epoch(current, epoch, rotate || removing, dm.is_some()) {
        return Err(conflict("epoch_changed"));
    }
    if scope.kind == Kind::Space && current == 0 {
        let is_owner: bool =
            query_scalar("SELECT owner_person_id = ? FROM server_settings WHERE id = 1")
                .bind(actor.person.as_slice())
                .fetch_one(&mut *db)
                .await?;
        if !is_owner {
            return Err(ApiError::forbidden("owner_required"));
        }
    }
    let device = actor
        .device
        .as_slice()
        .try_into()
        .map_err(|_| ApiError::internal("invalid_stored_device"))?;
    let bytes = checked_envelope(db, actor, context, device, envelope).await?;
    let id = encode(&scope.id);
    query("INSERT INTO key_epochs (scope_id, epoch, commitment, excluded) VALUES (?, ?, ?, ?)")
        .bind(&id)
        .bind(epoch)
        .bind(commitment.as_slice())
        .bind(serde_json::to_string(&rotation.excluded).expect("string set serializes"))
        .execute(&mut *db)
        .await?;
    query(
        "INSERT INTO key_envelopes (scope_id, epoch, recipient_device, sender_device, envelope)
           VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(epoch)
    .bind(&actor.device)
    .bind(&actor.device)
    .bind(bytes)
    .execute(&mut *db)
    .await?;
    query("UPDATE key_scopes SET rotate = FALSE WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(dm)
}

/// A stored person ID.
fn person(bytes: Vec<u8>) -> ApiResult<PersonId> {
    bytes
        .try_into()
        .map_err(|_| ApiError::internal("invalid_stored_person"))
}

/// The next epoch can start when the scope has none yet or needs a rotation. Either
/// person in a DM may also start one at any time: their app re-keys a DM once it has
/// pinned who it is with, so no key shared before then can read later messages.
fn may_start_epoch(current: i64, epoch: i64, rotate: bool, dm: bool) -> bool {
    current.checked_add(1) == Some(epoch) && (current == 0 || rotate || dm)
}

#[derive(Deserialize)]
pub struct NewEpoch {
    #[serde(flatten)]
    rotation: Rotation,
    scope: Scope,
    epoch: i64,
    commitment: String,
    envelope: String,
}

pub async fn new_epoch(
    State(app): State<App>,
    headers: HeaderMap,
    body: Result<Json<NewEpoch>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let NewEpoch {
        rotation,
        scope,
        epoch,
        commitment,
        envelope,
    } = payload(body)?;
    let context = EnvelopeContext {
        server_id: space(&app).id,
        scope,
        epoch,
        commitment: decode(&commitment)?,
    };
    let (mut tx, actor) = authenticate(&app, &headers).await?;
    let dm = start_epoch(&mut tx, &actor, context, &envelope, &rotation).await?;
    tx.commit().await?;
    // A DM's new epoch only gives its two people something to wrap or read.
    app.signal(dm.map_or(Change::Keys, Change::Access));
    Ok(StatusCode::CREATED)
}

pub async fn upload(
    State(app): State<App>,
    headers: HeaderMap,
    body: Result<Json<Upload>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let Upload {
        need: KeyNeed {
            scope,
            epoch,
            device,
        },
        envelope,
    } = payload(body)?;
    let device = decode::<32>(&device)?;
    let (mut tx, actor) = authenticate(&app, &headers).await?;
    let (current, _) = read_epoch(&mut tx, &actor, scope).await?;
    if !(1..=current).contains(&epoch) {
        return Err(conflict("epoch_changed"));
    }
    let id = encode(&scope.id);
    let recipient: Vec<u8> = query_scalar("SELECT d.person_id FROM member_devices d JOIN scope_readers r ON d.person_id = r.person_id WHERE d.device_id = ? AND r.scope_id = ?")
        .bind(device.as_slice()).bind(&id).fetch_optional(&mut *tx).await?.ok_or(ApiError::forbidden("recipient_read_denied"))?;
    let (commitment, excluded): (Vec<u8>, String) =
        query_as("SELECT commitment, excluded FROM key_epochs WHERE scope_id = ? AND epoch = ?")
            .bind(&id)
            .bind(epoch)
            .fetch_one(&mut *tx)
            .await?;
    let excluded = exclusions(&excluded)?;
    if excluded.contains(&rusttalk_core::keys::exclusion_id(&recipient, &device))
        || excluded.contains(&rusttalk_core::keys::exclusion_id(
            &actor.person,
            &actor.device,
        ))
    {
        return Err(ApiError::forbidden("recipient_read_denied"));
    }
    let context = EnvelopeContext {
        server_id: space(&app).id,
        scope,
        epoch,
        commitment: stored_commitment(commitment)?,
    };
    let bytes = checked_envelope(&mut tx, &actor, context, &device, &envelope).await?;
    let inserted = query("INSERT INTO key_envelopes (scope_id, epoch, recipient_device, sender_device, envelope)
        SELECT ?, ?, ?, ?, ? WHERE NOT EXISTS (
            SELECT 1 FROM key_envelope_rejections
            WHERE scope_id = ? AND epoch = ? AND recipient_device = ? AND sender_person = ?
        ) ON CONFLICT (scope_id, epoch, recipient_device) DO UPDATE
        SET sender_device = excluded.sender_device, envelope = excluded.envelope
        WHERE NOT EXISTS (SELECT 1 FROM member_devices WHERE device_id = key_envelopes.sender_device)")
        .bind(&id).bind(epoch).bind(device.as_slice()).bind(&actor.device).bind(bytes)
        .bind(&id).bind(epoch).bind(device.as_slice()).bind(actor.person.as_slice())
        .execute(&mut *tx).await?.rows_affected();
    tx.commit().await?;
    if inserted != 0 {
        app.notify(Event::KeysNeeded(KeyNeed {
            scope,
            epoch,
            device: encode(&device),
        }));
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct Rejection {
    scope: Scope,
    epoch: i64,
    sender: String,
    envelope: String,
}

pub async fn reject(
    State(app): State<App>,
    headers: HeaderMap,
    body: Result<Json<Rejection>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let Rejection {
        scope,
        epoch,
        sender,
        envelope,
    } = payload(body)?;
    let sender = decode::<32>(&sender)?;
    let envelope = decode_bytes(&envelope)?;
    let (mut tx, actor) = authenticate(&app, &headers).await?;
    read_epoch(&mut tx, &actor, scope).await?;
    let id = encode(&scope.id);
    // A stale rejection must leave any replacement envelope alone.
    let removed = query(
        "DELETE FROM key_envelopes WHERE scope_id = ? AND epoch = ?
        AND recipient_device = ? AND sender_device = ? AND envelope = ?",
    )
    .bind(&id)
    .bind(epoch)
    .bind(&actor.device)
    .bind(sender.as_slice())
    .bind(envelope)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if removed != 0 {
        query(
            "INSERT INTO key_envelope_rejections (scope_id, epoch, recipient_device, sender_person)
            SELECT ?, ?, ?, person_id FROM member_devices WHERE device_id = ?
            ON CONFLICT (scope_id, epoch, recipient_device, sender_person) DO NOTHING",
        )
        .bind(&id)
        .bind(epoch)
        .bind(&actor.device)
        .bind(sender.as_slice())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    if removed != 0 {
        app.notify(Event::KeysNeeded(KeyNeed {
            scope,
            epoch,
            device: encode(&actor.device),
        }));
        // The slot reopened, so other readers must recheck to learn they can wrap it.
        app.signal(Change::Keys);
    }
    Ok(StatusCode::NO_CONTENT)
}

pub fn changed(app: &App, person: &[u8], device: Option<&[u8]>) {
    app.notify(Event::MemberChanged {
        person: encode(person),
        device: device.map(encode),
        profile: None,
    });
}

/// Tell clients only this member's profile changed, so they update that member without
/// reloading keys or the directory. Without a profile it is a plain member change.
pub fn profile_changed(app: &App, person: &[u8], profile: Option<MemberProfile>) {
    app.notify(profile_event(person, profile));
}

fn profile_event(person: &[u8], profile: Option<MemberProfile>) -> Event {
    let event = Event::MemberChanged {
        person: encode(person),
        device: None,
        profile: profile.map(Box::new),
    };
    // A notice too big for older apps' event frames goes without the profile.
    match serde_json::to_vec(&event) {
        Ok(bytes) if bytes.len() <= MAX_INLINE_EVENT_BYTES => event,
        _ => Event::MemberChanged {
            person: encode(person),
            device: None,
            profile: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusttalk_core::identity::DeviceIdentity;

    #[test]
    fn a_profile_too_big_for_older_apps_is_left_out() {
        let profile = |len: usize| MemberProfile {
            display_name_ct: Some("a".repeat(len)),
            avatar_hash: None,
            bio_ct: None,
            status_ct: None,
            local_time_ct: None,
            banner_ct: None,
            banner_picture_hash: None,
            guestbook: None,
            hide_offline: false,
            avatar_initialized: true,
            voice_muted: false,
            timeout_until: None,
        };
        let inline = |event: Event| match event {
            Event::MemberChanged { profile, .. } => profile.is_some(),
            _ => unreachable!(),
        };
        assert!(inline(profile_event(&[1; 32], Some(profile(1500)))));
        assert!(!inline(profile_event(&[1; 32], Some(profile(4000)))));
    }

    #[test]
    fn a_dm_can_be_rekeyed_by_its_people_but_a_channel_only_when_flagged() {
        assert!(may_start_epoch(0, 1, false, false));
        assert!(may_start_epoch(3, 4, true, false));
        assert!(!may_start_epoch(3, 4, false, false));
        assert!(may_start_epoch(3, 4, false, true));
        // Still only the next epoch.
        assert!(!may_start_epoch(3, 5, false, true));
        assert!(!may_start_epoch(3, 3, true, true));
    }

    #[tokio::test]
    async fn only_a_new_signed_removal_for_a_reader_authorizes_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::store::open(dir.path()).await.unwrap();
        let mut tx = crate::store::write(&db).await.unwrap();
        let (words, device) = DeviceIdentity::create("device").unwrap();
        let (other, stranger) = DeviceIdentity::create("other").unwrap();
        let scope = Scope {
            kind: Kind::Space,
            id: [7; 32],
        };
        init_space(&mut tx, &scope.id).await.unwrap();
        query("INSERT INTO members (person_id, joined_at) VALUES (?,0)")
            .bind(device.certificate.person_id().as_slice())
            .execute(&mut *tx)
            .await
            .unwrap();
        let signing = device.certificate.signing_key().to_bytes();
        let proof = |phrase, person| {
            encode(
                &rusttalk_core::identity::revoke_device(phrase, person, signing)
                    .unwrap()
                    .to_bytes(),
            )
        };
        let mut request = Rotation {
            excluded: Excluded::from([rusttalk_core::keys::certificate_id(&device.certificate)]),
            revocations: vec![(
                encode(device.certificate.person_id()),
                proof(&words, device.certificate.person_id()),
            )],
        };
        assert_eq!(
            check_rotation(&mut tx, scope, 0, &request)
                .await
                .unwrap_err()
                .code,
            "unknown_removed_device"
        );
        register_device(&mut tx, &device.certificate).await.unwrap();
        assert!(check_rotation(&mut tx, scope, 0, &request).await.unwrap());
        query("INSERT INTO revocations (person_id,device_id,record) VALUES (?,?,?)")
            .bind(device.certificate.person_id().as_slice())
            .bind(signing.as_slice())
            .bind(decode_bytes(&request.revocations[0].1).unwrap())
            .execute(&mut *tx)
            .await
            .unwrap();
        query("DELETE FROM member_devices WHERE device_id=?")
            .bind(signing.as_slice())
            .execute(&mut *tx)
            .await
            .unwrap();
        assert!(check_rotation(&mut tx, scope, 0, &request).await.unwrap());
        query("INSERT INTO key_epochs (scope_id,epoch,commitment,excluded) VALUES (?,1,zeroblob(32),?)").bind(encode(&scope.id)).bind(serde_json::to_string(&request.excluded).unwrap()).execute(&mut *tx).await.unwrap();
        assert!(!check_rotation(&mut tx, scope, 1, &request).await.unwrap());
        assert_eq!(
            check_rotation(&mut tx, scope, 1, &Rotation::default())
                .await
                .unwrap_err()
                .status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        request.revocations[0].1 = proof(&other, stranger.certificate.person_id());
        assert!(check_rotation(&mut tx, scope, 0, &request).await.is_err());
        request.revocations[0].0 = encode(stranger.certificate.person_id());
        assert!(check_rotation(&mut tx, scope, 0, &request).await.is_err());
    }

    /// A member with one device `[person; 32]`, with or without a PQ tail.
    async fn pq_member(tx: &mut SqliteConnection, person: u8, pq: bool) -> anyhow::Result<()> {
        query("INSERT INTO members (person_id, joined_at) VALUES (?, 0)")
            .bind(vec![person; 32])
            .execute(&mut *tx)
            .await?;
        pq_device(tx, person, person, pq).await
    }

    async fn pq_device(
        tx: &mut SqliteConnection,
        device: u8,
        person: u8,
        pq: bool,
    ) -> anyhow::Result<()> {
        query("INSERT INTO member_devices (device_id, person_id, certificate, pq) VALUES (?, ?, x'00', ?)")
            .bind(vec![device; 32]).bind(vec![person; 32]).bind(pq.then(|| vec![1u8]))
            .execute(&mut *tx).await?;
        Ok(())
    }

    /// A new epoch wrapped for these devices with these envelope sizes, as `start_epoch`
    /// leaves it: the rotate flag cleared.
    async fn pq_epoch(
        tx: &mut SqliteConnection,
        scope: &str,
        epoch: i64,
        wraps: &[(u8, usize)],
    ) -> anyhow::Result<()> {
        query("INSERT INTO key_epochs (scope_id, epoch, commitment) VALUES (?, ?, zeroblob(32))")
            .bind(scope)
            .bind(epoch)
            .execute(&mut *tx)
            .await?;
        for &(device, size) in wraps {
            query("INSERT INTO key_envelopes (scope_id, epoch, recipient_device, sender_device, envelope) VALUES (?, ?, ?, ?, zeroblob(?))")
                .bind(scope).bind(epoch).bind(vec![device; 32]).bind(vec![device; 32]).bind(size as i64)
                .execute(&mut *tx).await?;
        }
        query("UPDATE key_scopes SET rotate = FALSE WHERE id = ?")
            .bind(scope)
            .execute(&mut *tx)
            .await?;
        Ok(())
    }

    /// A scope's rotate flag and when it was last asked for post-quantum.
    async fn pq_flag(
        tx: &mut SqliteConnection,
        scope: &str,
    ) -> anyhow::Result<(bool, Option<i64>)> {
        Ok(
            query_as("SELECT rotate, pq_rotated_at FROM key_scopes WHERE id = ?")
                .bind(scope)
                .fetch_one(tx)
                .await?,
        )
    }

    /// `request_pq_rotations`, checking that the read-only `pq_rotation_due` agrees.
    async fn ask_pq(tx: &mut SqliteConnection, now: i64) -> anyhow::Result<u64> {
        let due = pq_rotation_due(&mut *tx, now).await?;
        let asked = request_pq_rotations(tx, now).await?;
        assert_eq!(due, asked != 0);
        Ok(asked)
    }

    async fn text_channel(tx: &mut SqliteConnection, id: &str, role: &str) -> anyhow::Result<()> {
        query("INSERT INTO categories (id, position, name_ct) VALUES (?, 0, x'00')")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        query("INSERT INTO channels (id, kind, category_id, position, name_ct) VALUES (?, 'text', ?, 0, x'00')")
            .bind(id).bind(id).execute(&mut *tx).await?;
        query("INSERT INTO channel_permissions (channel_id, role_id, flags) VALUES (?, ?, 1)")
            .bind(id)
            .bind(role)
            .execute(&mut *tx)
            .await?;
        query("INSERT INTO key_scopes (id, kind, channel_id) VALUES (?, 'channel', ?)")
            .bind(id)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_scope_rotates_for_pq_once_all_devices_have_a_tail() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let db = crate::store::open(dir.path()).await?;
        let mut tx = crate::store::write(&db).await?;
        let (alice, bob) = (1u8, 2u8);
        pq_member(&mut tx, alice, true).await?;
        pq_member(&mut tx, bob, false).await?;
        init_space(&mut tx, &[7; 32]).await?;
        let dm = encode(&[9; 32]);
        query("INSERT INTO channels (id, kind, position, dm_first, dm_second) VALUES (?, 'dm', 0, ?, ?)")
            .bind(&dm).bind(vec![alice; 32]).bind(vec![bob; 32]).execute(&mut *tx).await?;
        query("INSERT INTO key_scopes (id, kind, channel_id) VALUES (?, 'channel', ?)")
            .bind(&dm)
            .bind(&dm)
            .execute(&mut *tx)
            .await?;
        let scopes = [encode(&[7; 32]), dm];
        let rotated = async |tx: &mut SqliteConnection, epoch, sizes: [usize; 2]| {
            for scope in &scopes {
                pq_epoch(tx, scope, epoch, &[(alice, sizes[0]), (bob, sizes[1])]).await?;
            }
            anyhow::Ok(())
        };
        let flagged = async |tx: &mut SqliteConnection| {
            query_scalar::<_, i64>("SELECT COUNT(*) FROM key_scopes WHERE rotate")
                .fetch_one(tx)
                .await
        };
        let (classic, hybrid) = (CLASSIC_ENVELOPE_LEN, HYBRID_ENVELOPE_LEN);
        let week = PQ_ROTATION_RETRY;

        // Alice has a tail and got a hybrid wrap, Bob has neither: not yet.
        rotated(&mut tx, 1, [hybrid, classic]).await?;
        assert_eq!(ask_pq(&mut tx, 0).await?, 0);

        // Bob's tail arrives: both the space and the DM rotate, once.
        query("UPDATE member_devices SET pq = x'01' WHERE device_id = ?")
            .bind(vec![bob; 32])
            .execute(&mut *tx)
            .await?;
        assert_eq!(ask_pq(&mut tx, 0).await?, 2);
        assert_eq!(flagged(&mut tx).await?, 2);
        assert_eq!(ask_pq(&mut tx, 1).await?, 0);

        // An older app takes the turn and wraps classic again: no new request that week.
        rotated(&mut tx, 2, [classic, classic]).await?;
        assert_eq!(ask_pq(&mut tx, 1).await?, 0);
        assert_eq!(ask_pq(&mut tx, week - 1).await?, 0);
        assert_eq!(flagged(&mut tx).await?, 0);
        // A week later the server asks once more.
        assert_eq!(ask_pq(&mut tx, week).await?, 2);

        // A newer app rotates with hybrid wraps only: nothing left to ask for.
        rotated(&mut tx, 3, [hybrid, hybrid]).await?;
        assert_eq!(ask_pq(&mut tx, 3 * week).await?, 0);

        // A device without a tail joins later and gets a classic wrap: wait for its tail.
        pq_device(&mut tx, 3, bob, false).await?;
        query("INSERT INTO key_envelopes (scope_id, epoch, recipient_device, sender_device, envelope) VALUES (?, 3, ?, ?, zeroblob(?))")
            .bind(&scopes[0]).bind(vec![3u8; 32]).bind(vec![alice; 32]).bind(classic as i64)
            .execute(&mut *tx).await?;
        assert_eq!(ask_pq(&mut tx, 4 * week).await?, 0);
        query("UPDATE member_devices SET pq = x'01' WHERE device_id = ?")
            .bind(vec![3u8; 32])
            .execute(&mut *tx)
            .await?;
        assert_eq!(ask_pq(&mut tx, 4 * week).await?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn pq_rotation_counts_only_reader_devices_and_leaves_removals_alone() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let db = crate::store::open(dir.path()).await?;
        let mut tx = crate::store::write(&db).await?;
        let (classic, hybrid) = (CLASSIC_ENVELOPE_LEN, HYBRID_ENVELOPE_LEN);
        let week = PQ_ROTATION_RETRY;
        // Alice and Bob have tails; Carol's device has none; Dave has no device at all.
        let (alice, bob, carol, dave) = (1u8, 2u8, 3u8, 4u8);
        pq_member(&mut tx, alice, true).await?;
        pq_member(&mut tx, bob, true).await?;
        pq_member(&mut tx, carol, false).await?;
        query("INSERT INTO members (person_id, joined_at) VALUES (?, 0)")
            .bind(vec![dave; 32])
            .execute(&mut *tx)
            .await?;
        for (person, role) in [(bob, "admin"), (dave, "moderator")] {
            query("INSERT INTO member_roles (person_id, role_id) VALUES (?, ?)")
                .bind(vec![person; 32])
                .bind(role)
                .execute(&mut *tx)
                .await?;
        }
        let space = encode(&[7; 32]);
        init_space(&mut tx, &[7; 32]).await?;
        // Bob reads a private channel; Carol isn't a reader there.
        text_channel(&mut tx, "private", "admin").await?;
        // Only Dave reads this one, and he has no device; Alice's wrap is from before she lost it.
        text_channel(&mut tx, "deviceless", "moderator").await?;
        // Bob reads this too, but it has no epoch yet.
        text_channel(&mut tx, "fresh", "admin").await?;
        pq_epoch(
            &mut tx,
            &space,
            1,
            &[(alice, classic), (bob, hybrid), (carol, classic)],
        )
        .await?;
        pq_epoch(&mut tx, "private", 1, &[(bob, classic)]).await?;
        pq_epoch(&mut tx, "deviceless", 1, &[(alice, classic)]).await?;
        // Bob's second device has no tail and no wrap yet: it still blocks the channel.
        pq_device(&mut tx, 5, bob, false).await?;
        assert_eq!(ask_pq(&mut tx, 0).await?, 0);

        // Its tail arrives: the private channel rotates although Carol has no tail.
        query("UPDATE member_devices SET pq = x'01' WHERE device_id = ?")
            .bind(vec![5u8; 32])
            .execute(&mut *tx)
            .await?;
        assert_eq!(ask_pq(&mut tx, 0).await?, 1);
        assert_eq!(pq_flag(&mut tx, "private").await?, (true, Some(0)));

        // Carol's device is revoked (its row and wraps go): the space no longer waits for it.
        query("DELETE FROM member_devices WHERE device_id = ?")
            .bind(vec![carol; 32])
            .execute(&mut *tx)
            .await?;
        assert_eq!(ask_pq(&mut tx, 0).await?, 1);
        assert_eq!(pq_flag(&mut tx, &space).await?, (true, Some(0)));
        // A scope without reader devices, or without an epoch, is never asked.
        assert_eq!(pq_flag(&mut tx, "deviceless").await?, (false, None));
        assert_eq!(pq_flag(&mut tx, "fresh").await?, (false, None));

        // An older app rotates both with classic wraps again.
        pq_epoch(&mut tx, &space, 2, &[(alice, classic)]).await?;
        pq_epoch(&mut tx, "private", 2, &[(bob, classic)]).await?;
        // A removal still flags at once during the week's wait.
        mark(&mut tx, &space).await?;
        assert_eq!(pq_flag(&mut tx, &space).await?, (true, Some(0)));
        // A week on, only the private channel is asked; the flagged space keeps its slot.
        assert_eq!(ask_pq(&mut tx, week).await?, 1);
        assert_eq!(pq_flag(&mut tx, "private").await?, (true, Some(week)));
        assert_eq!(pq_flag(&mut tx, &space).await?, (true, Some(0)));
        Ok(())
    }

    /// The real hourly check and a real `new_epoch`: the flag is announced, an app's rotation
    /// clears it, and the space key is usable again.
    #[tokio::test]
    async fn a_pq_rotation_is_announced_and_cleared_by_a_new_epoch() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let app = crate::testing::app(dir.path(), 1).await?;
        let (_, device) = DeviceIdentity::create("device")?;
        let person = *device.certificate.person_id();
        let device_id = device.certificate.signing_key().to_bytes();
        query("INSERT INTO members (person_id, joined_at) VALUES (?, 0)")
            .bind(person.as_slice())
            .execute(&app.db)
            .await?;
        query("INSERT INTO sessions (token_hash, person_id, device_id, ip, expires_at, session_id) VALUES (?, ?, ?, '192.0.2.1', ?, x'09')")
            .bind(hash(&[9; 32]).as_slice()).bind(person.as_slice()).bind(device_id.as_slice())
            .bind(i64::MAX).execute(&app.db).await?;
        let scope = space(&app);
        let id = encode(&scope.id);
        {
            let mut tx = crate::store::write(&app.db).await?;
            register_device(&mut tx, &device.certificate).await?;
            let tail = checked_pq(&device.certificate, &encode(&tail(&device)))?;
            store_pq(&mut tx, &device_id, &tail).await?;
            init_space(&mut tx, &scope.id).await?;
            tx.commit().await?;
        }
        let mut changes = app.changes.subscribe();
        let keys_signalled = |changes: &mut tokio::sync::broadcast::Receiver<Change>| {
            std::iter::from_fn(|| changes.try_recv().ok()).any(|c| matches!(c, Change::Keys))
        };
        let space_epoch_now = async || {
            let mut tx = app.db.begin().await?;
            anyhow::Ok(space_epoch(&mut tx, &app).await.map_err(|error| error.code))
        };

        // Nothing is due yet: no writer taken, nothing announced.
        assert_eq!(crate::store::pq_rotations(&app, 0).await, 0);
        assert!(!keys_signalled(&mut changes));

        // Epoch 1 has a classic wrap for this device, whose tail is stored: due.
        {
            let mut tx = crate::store::write(&app.db).await?;
            pq_epoch(&mut tx, &id, 1, &[]).await?;
            query("INSERT INTO key_envelopes (scope_id, epoch, recipient_device, sender_device, envelope) VALUES (?, 1, ?, ?, zeroblob(?))")
                .bind(&id).bind(device_id.as_slice()).bind(device_id.as_slice()).bind(CLASSIC_ENVELOPE_LEN as i64)
                .execute(&mut *tx).await?;
            tx.commit().await?;
        }
        assert_eq!(space_epoch_now().await?, Ok(1));
        assert_eq!(crate::store::pq_rotations(&app, 0).await, 1);
        assert!(keys_signalled(&mut changes));
        assert_eq!(space_epoch_now().await?, Err("space_key_unavailable"));

        // The app rotates with a hybrid wrap to itself.
        let key = rusttalk_core::keys::random_key()?;
        let context = EnvelopeContext::new(scope.id, scope, 2, &key);
        let pq = PqCertificate::verify(person, &device.pq_certificate()?)?;
        let envelope = context.wrap_hybrid(&key, &pq, &device)?;
        let body = serde_json::from_value(serde_json::json!({
            "scope": scope,
            "epoch": 2,
            "commitment": encode(&context.commitment),
            "envelope": encode(&envelope),
        }))?;
        let status = new_epoch(
            State(app.clone()),
            crate::testing::as_person(9),
            Ok(Json(body)),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        let mut tx = app.db.begin().await?;
        assert_eq!(pq_flag(&mut tx, &id).await?, (false, Some(0)));
        drop(tx);
        assert_eq!(space_epoch_now().await?, Ok(2));
        assert_eq!(crate::store::pq_rotations(&app, PQ_ROTATION_RETRY).await, 0);
        Ok(())
    }

    #[tokio::test]
    async fn device_cap_allows_registered_devices_and_reuses_freed_slots() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::store::open(dir.path()).await.unwrap();
        let mut tx = crate::store::write(&db).await.unwrap();
        let (words, first) = DeviceIdentity::create("first").unwrap();
        query("INSERT INTO members (person_id, joined_at) VALUES (?, 0)")
            .bind(first.certificate.person_id().as_slice())
            .execute(&mut *tx)
            .await
            .unwrap();
        assert!(register_device(&mut tx, &first.certificate).await.unwrap());
        for _ in 1..10 {
            let device = DeviceIdentity::add_device(&words, "other").unwrap();
            assert!(register_device(&mut tx, &device.certificate).await.unwrap());
        }
        assert!(!register_device(&mut tx, &first.certificate).await.unwrap());
        let extra = DeviceIdentity::add_device(&words, "extra").unwrap();
        assert_eq!(
            register_device(&mut tx, &extra.certificate)
                .await
                .unwrap_err()
                .code,
            "device_limit"
        );
        query("DELETE FROM member_devices WHERE device_id = ?")
            .bind(first.certificate.signing_key().as_bytes().as_slice())
            .execute(&mut *tx)
            .await
            .unwrap();
        assert!(register_device(&mut tx, &extra.certificate).await.unwrap());
    }

    /// A member's real device signed in with `crate::auth::sign_in`, optionally with a PQ tail.
    async fn sign_in_with(
        app: &App,
        identity: &DeviceIdentity,
        pq: Option<&[u8]>,
    ) -> ApiResult<()> {
        let headers = crate::testing::as_person(1);
        let Json(challenge) = crate::auth::challenge(State(app.clone()), headers.clone()).await?;
        let server_id = space(app).id;
        let mut request = rusttalk_core::auth::SignIn::signed(
            identity,
            &decode(&challenge.challenge)?,
            &server_id,
            None,
        )
        .unwrap();
        request.pq = pq.map(encode);
        crate::auth::sign_in(State(app.clone()), headers, Ok(Json(request)))
            .await
            .map(drop)
    }

    fn tail(identity: &DeviceIdentity) -> Vec<u8> {
        identity.pq_certificate().unwrap()[PUBLIC_CERT_LEN..].to_vec()
    }

    async fn stored_pq(app: &App, identity: &DeviceIdentity) -> Option<Vec<u8>> {
        query_scalar("SELECT pq FROM member_devices WHERE device_id = ?")
            .bind(identity.certificate.signing_key().as_bytes().as_slice())
            .fetch_optional(&app.db)
            .await
            .unwrap()
            .flatten()
    }

    #[tokio::test]
    async fn sign_in_stores_a_checked_pq_tail_once() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let app = crate::testing::app(dir.path(), 1).await?;
        let (words, device) = DeviceIdentity::create("device")?;
        let other = DeviceIdentity::add_device(&words, "other")?;
        let (_, stranger) = DeviceIdentity::create("stranger")?;
        query("INSERT INTO members (person_id, joined_at) VALUES (?, 0)")
            .bind(device.certificate.person_id().as_slice())
            .execute(&app.db)
            .await?;
        let mut events = app.changes.subscribe();
        let code = |result: ApiResult<()>| result.unwrap_err().code;

        // A bad signature, a short tail, or a tail moved from another device or person.
        let mut forged = tail(&device);
        *forged.last_mut().unwrap() ^= 1;
        for bad in [
            forged,
            tail(&device)[1..].to_vec(),
            tail(&other),
            tail(&stranger),
        ] {
            assert_eq!(
                code(sign_in_with(&app, &device, Some(&bad)).await),
                "invalid_pq"
            );
        }
        assert!(stored_pq(&app, &device).await.is_none());

        // An old app signs in without one; the same device later sends a valid one.
        // What sign-in sent: (a member change, only a session change).
        let mut sent = || {
            let (mut member, mut session) = (false, false);
            while let Ok(change) = events.try_recv() {
                match change {
                    Change::Update(notice) => {
                        member |= matches!(
                            notice.update,
                            rusttalk_core::presence::Update::Event(Event::MemberChanged { .. })
                        )
                    }
                    Change::Session(_) => session = true,
                    _ => {}
                }
            }
            (member, session && !member)
        };
        sign_in_with(&app, &device, None).await?;
        sent();
        sign_in_with(&app, &device, Some(&tail(&device))).await?;
        assert_eq!(stored_pq(&app, &device).await, Some(tail(&device)));
        assert_eq!(sent(), (true, false), "a new tail is a member change");

        // Sending it again, or leaving it out, changes nothing.
        sign_in_with(&app, &device, Some(&tail(&device))).await?;
        assert_eq!(sent(), (false, true), "the same tail is only a new session");
        sign_in_with(&app, &device, None).await?;
        assert_eq!(stored_pq(&app, &device).await, Some(tail(&device)));

        // A different stored tail is never replaced.
        query("UPDATE member_devices SET pq = x'00' WHERE device_id = ?")
            .bind(device.certificate.signing_key().as_bytes().as_slice())
            .execute(&app.db)
            .await?;
        assert_eq!(
            code(sign_in_with(&app, &device, Some(&tail(&device))).await),
            "device_pq_changed"
        );
        assert_eq!(stored_pq(&app, &device).await, Some(vec![0]));

        // A new device can bring its tail on its first sign-in.
        sign_in_with(&app, &other, Some(&tail(&other))).await?;
        assert_eq!(stored_pq(&app, &other).await, Some(tail(&other)));
        Ok(())
    }

    #[tokio::test]
    async fn the_directory_lists_pq_ids_and_tails_come_in_batches() -> anyhow::Result<()> {
        use crate::testing::{as_person, person};
        let dir = tempfile::tempdir()?;
        let app = crate::testing::app(dir.path(), 2).await?;
        for (device, owner, pq) in [(1u8, 1, Some(vec![9; 3])), (2, 2, None)] {
            query("INSERT INTO member_devices (device_id, person_id, certificate, pq) VALUES (?, ?, x'00', ?)")
                .bind(vec![device; 32]).bind(person(owner)).bind(pq).execute(&app.db).await?;
        }
        let Json(listed) = devices(State(app.clone()), as_person(2)).await?;
        let ids: Vec<_> = listed.into_iter().map(|device| device.pq_id).collect();
        assert_eq!(ids, [Some(encode(&hash(&[9; 3])[..16])), None]);

        let ask = |devices: Vec<String>| {
            pq_tails(
                State(app.clone()),
                as_person(2),
                Ok(Json(PqRequest { devices })),
            )
        };
        // Devices without a tail, or unknown here, are left out.
        let mut wanted = vec![encode(&[1; 32]), encode(&[2; 32])];
        wanted.resize(PQ_BATCH, encode(&[3; 32]));
        let Json(tails) = ask(wanted.clone()).await?;
        assert_eq!(tails.len(), 1);
        assert_eq!(
            (tails[0].device.as_str(), tails[0].pq.as_str()),
            (encode(&[1; 32]).as_str(), encode(&[9; 3]).as_str())
        );
        wanted.push(encode(&[1; 32]));
        assert_eq!(ask(wanted).await.err().unwrap().code, "too_many_devices");
        Ok(())
    }

    #[tokio::test]
    async fn hybrid_envelopes_need_a_recipient_tail_and_a_valid_signature() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::store::open(dir.path()).await.unwrap();
        let mut tx = crate::store::write(&db).await.unwrap();
        let (_, sender) = DeviceIdentity::create("sender").unwrap();
        let (_, recipient) = DeviceIdentity::create("recipient").unwrap();
        for identity in [&sender, &recipient] {
            query("INSERT INTO members (person_id, joined_at) VALUES (?, 0)")
                .bind(identity.certificate.person_id().as_slice())
                .execute(&mut *tx)
                .await
                .unwrap();
            register_device(&mut tx, &identity.certificate)
                .await
                .unwrap();
        }
        let actor = Actor {
            person: *sender.certificate.person_id(),
            device: sender.certificate.signing_key().to_bytes().to_vec(),
            ip: String::new(),
            at: 0,
            session_id: Vec::new(),
            expires_at: 0,
        };
        let key = rusttalk_core::keys::random_key().unwrap();
        let scope = Scope {
            kind: Kind::Space,
            id: [7; 32],
        };
        let context = EnvelopeContext::new([3; 32], scope, 1, &key);
        let device = recipient.certificate.signing_key().as_bytes();
        let classic = context.wrap(&key, &recipient.certificate, &sender).unwrap();
        let pq = PqCertificate::verify(
            *recipient.certificate.person_id(),
            &recipient.pq_certificate().unwrap(),
        )
        .unwrap();
        let hybrid = context.wrap_hybrid(&key, &pq, &sender).unwrap();
        assert_eq!(hybrid.len(), HYBRID_ENVELOPE_LEN);
        let check = async |tx: &mut SqliteConnection, bytes: &[u8]| {
            checked_envelope(tx, &actor, context, device, &encode(bytes))
                .await
                .map(|_| ())
                .map_err(|error| error.code)
        };
        assert_eq!(check(&mut tx, &classic).await, Ok(()));
        // The recipient hasn't published an X-Wing key, so it couldn't open this.
        assert_eq!(check(&mut tx, &hybrid).await, Err("invalid_envelope"));
        let tail = checked_pq(&recipient.certificate, &encode(&tail(&recipient))).unwrap();
        assert!(store_pq(&mut tx, device, &tail).await.unwrap());
        assert_eq!(check(&mut tx, &hybrid).await, Ok(()));
        assert_eq!(check(&mut tx, &classic).await, Ok(()));
        let mut signature = hybrid.clone();
        *signature.last_mut().unwrap() ^= 1;
        let mut version = hybrid.clone();
        version[0] = 0x03;
        for bad in [
            signature,
            version,
            hybrid[..HYBRID_ENVELOPE_LEN - 1].to_vec(),
            [hybrid.as_slice(), &[0]].concat(),
        ] {
            assert_eq!(check(&mut tx, &bad).await, Err("invalid_envelope"));
        }
    }

    /// `GET /v1/keys` lists pending envelopes in the order the SQL `ORDER BY` used to give.
    #[tokio::test]
    async fn get_keys_lists_pending_in_scope_epoch_device_order() -> anyhow::Result<()> {
        use crate::testing::{app, as_person, person};
        let dir = tempfile::tempdir()?;
        let app = app(dir.path(), 3).await?;
        // Encoded IDs sort differently from their bytes, and all rows go in out of order.
        let dm = encode(&[0x41; 32]);
        query("INSERT INTO channels (id, kind, position, dm_first, dm_second) VALUES (?, 'dm', 0, ?, ?)")
            .bind(&dm).bind(person(1)).bind(person(2)).execute(&app.db).await?;
        query("INSERT INTO key_scopes (id, kind, channel_id) VALUES (?, 'channel', ?)")
            .bind(&dm)
            .bind(&dm)
            .execute(&app.db)
            .await?;
        for id in [[0xf0; 32], [0x10; 32], [0x9a; 32]] {
            query("INSERT INTO key_scopes (id, kind) VALUES (?, 'space')")
                .bind(encode(&id))
                .execute(&app.db)
                .await?;
        }
        for (scope, epoch) in [
            ([0x9a; 32], 2),
            ([0x41; 32], 3),
            ([0x10; 32], 1),
            ([0xf0; 32], 1),
            ([0x9a; 32], 1),
            ([0x41; 32], 1),
        ] {
            query(
                "INSERT INTO key_epochs (scope_id, epoch, commitment) VALUES (?, ?, zeroblob(32))",
            )
            .bind(encode(&scope))
            .bind(epoch)
            .execute(&app.db)
            .await?;
        }
        for (device, owner) in [(0xc0, 2), (0x07, 1), (0x80, 3), (0x33, 2), (0xfe, 1)] {
            query("INSERT INTO member_devices (device_id, person_id, certificate) VALUES (?, ?, x'00')")
                .bind(vec![device; 32]).bind(person(owner)).execute(&app.db).await?;
        }
        let old: Vec<NeedRow> = query_as(
            "SELECT e.scope_id, k.kind, e.epoch, d.device_id
             FROM scope_readers a JOIN key_scopes k ON a.scope_id = k.id
             JOIN key_epochs e ON a.scope_id = e.scope_id
             JOIN scope_readers r ON a.scope_id = r.scope_id
             JOIN member_devices d ON r.person_id = d.person_id
             WHERE a.person_id = ? ORDER BY e.scope_id, e.epoch, d.device_id",
        )
        .bind(person(1))
        .fetch_all(&app.db)
        .await?;
        let expected = needs(old)?;
        // 4 space epochs x all 5 devices, plus 2 DM epochs x the 4 devices of persons 1 and 2.
        assert_eq!(expected.len(), 4 * 5 + 2 * 4);
        let Json(state) = state(State(app), as_person(1)).await?;
        assert_eq!(state.pending, expected);
        Ok(())
    }

    /// A flood of made-up removals is cut to what older apps accept, keeping the reader's
    /// own and those of devices this server knew.
    #[tokio::test]
    async fn served_revocations_stay_within_older_apps_limit() -> anyhow::Result<()> {
        use crate::testing::{app, person};
        let dir = tempfile::tempdir()?;
        let app = app(dir.path(), 3).await?;
        let mut tx = crate::store::write(&app.db).await?;
        let insert = |owner: u8, device: Vec<u8>, record: &'static [u8]| {
            query("INSERT INTO revocations (person_id, device_id, record) VALUES (?, ?, ?)")
                .bind(person(owner))
                .bind(device)
                .bind(record)
        };
        for i in 0..4200u32 {
            let device = [i.to_be_bytes().as_slice(), &[0; 28]].concat();
            insert(2, device, b"made up").execute(&mut *tx).await?;
        }
        insert(3, vec![3; 32], b"known here")
            .execute(&mut *tx)
            .await?;
        query("INSERT INTO message_senders VALUES (?, ?, x'03')")
            .bind(vec![3; 32])
            .bind(person(3))
            .execute(&mut *tx)
            .await?;
        insert(1, vec![1; 32], b"own").execute(&mut *tx).await?;
        let served = served_revocations(&mut tx, &[1; 32]).await?;
        assert_eq!(served.len(), 4096);
        assert_eq!(served[0], (person(1), b"own".to_vec()));
        assert_eq!(served[1], (person(3), b"known here".to_vec()));
        Ok(())
    }
}
