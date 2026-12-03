//! Guestbooks (#786): short notes from others on the back of a member's profile card,
//! kept on this server only. The server stores ciphertext signed by the writer's device and
//! decides who may write, approve, see and remove notes; apps learn of changes through
//! `member_changed`.

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
};
use ed25519_dalek::VerifyingKey;
use rusttalk_core::{
    auth::{decode, decode_bytes, encode},
    guestbook::{self as notes, MAX_SHOWN, MAX_WAITING, Mode, Note, WAITING_SECONDS},
    keys::{MemberProfile, Metadata},
};
use serde::Deserialize;
use sqlx::{SqliteConnection, query, query_as, query_scalar};

use crate::{
    ApiError, ApiResult, App,
    auth::{Actor, authenticate, authenticate_read},
    keys, limits, metadata, payload,
    roles::{self, Permission},
    store::audit_details,
    timeouts,
};

/// The stored form of a mode a member may pick.
pub fn stored(mode: Mode) -> ApiResult<&'static str> {
    match mode {
        Mode::Off => Ok("off"),
        Mode::Approve => Ok("approve"),
        Mode::Open => Ok("open"),
        Mode::Unknown => Err(ApiError::bad_request("invalid_guestbook_mode")),
    }
}

pub fn mode(stored: &str) -> Mode {
    match stored {
        "off" => Mode::Off,
        "open" => Mode::Open,
        _ => Mode::Approve,
    }
}

/// Drop waiting notes their owner never approved in time.
async fn expire(db: &mut SqliteConnection, now: i64) -> ApiResult<()> {
    query("DELETE FROM guestbook_notes WHERE NOT approved AND written_at <= ?")
        .bind(now - WAITING_SECONDS)
        .execute(db)
        .await?;
    Ok(())
}

/// The owner's mode, or `member_not_found`.
async fn owner_mode(db: &mut SqliteConnection, owner: &[u8]) -> ApiResult<Mode> {
    let stored: Option<String> =
        query_scalar("SELECT guestbook_mode FROM members WHERE person_id = ?")
            .bind(owner)
            .fetch_optional(db)
            .await?;
    stored
        .map(|stored| mode(&stored))
        .ok_or_else(|| ApiError::not_found("member_not_found"))
}

/// How many notes in `owner`'s guestbook are shown and waiting, leaving out `writer`'s.
async fn counts(db: &mut SqliteConnection, owner: &[u8], writer: &[u8]) -> ApiResult<(u32, u32)> {
    let (shown, waiting): (i64, i64) = query_as(
        "SELECT COALESCE(SUM(approved), 0), COALESCE(SUM(NOT approved), 0)
         FROM guestbook_notes WHERE owner_id = ? AND writer_id <> ?",
    )
    .bind(owner)
    .bind(writer)
    .fetch_one(db)
    .await?;
    Ok((
        u32::try_from(shown).unwrap_or(u32::MAX),
        u32::try_from(waiting).unwrap_or(u32::MAX),
    ))
}

/// `person` is leaving or being removed, and their notes with them: those guestbooks
/// change too. The plain member change sent after the commit makes apps reload them.
pub async fn writer_removed(db: &mut SqliteConnection, person: &[u8]) -> ApiResult<()> {
    query(
        "UPDATE members SET guestbook_rev = guestbook_rev + 1
         WHERE person_id IN (SELECT owner_id FROM guestbook_notes WHERE writer_id = ?)",
    )
    .bind(person)
    .execute(db)
    .await?;
    Ok(())
}

/// A revoked device's notes go, and their guestbooks change: the owners' new profiles,
/// for [`owners_changed`] once the caller has committed.
pub async fn device_revoked(
    db: &mut SqliteConnection,
    writer: &[u8],
    device: &[u8],
) -> ApiResult<Vec<(Vec<u8>, Option<MemberProfile>)>> {
    let owners: Vec<Vec<u8>> = query_scalar(
        "DELETE FROM guestbook_notes WHERE writer_id = ? AND writer_device = ?
         RETURNING owner_id",
    )
    .bind(writer)
    .bind(device)
    .fetch_all(&mut *db)
    .await?;
    let mut changed = Vec::with_capacity(owners.len());
    for owner in owners {
        query("UPDATE members SET guestbook_rev = guestbook_rev + 1 WHERE person_id = ?")
            .bind(&owner)
            .execute(&mut *db)
            .await?;
        let profile = metadata::profile(&mut *db, &owner).await?;
        changed.push((owner, profile));
    }
    Ok(changed)
}

pub fn owners_changed(app: &App, owners: Vec<(Vec<u8>, Option<MemberProfile>)>) {
    for (owner, profile) in owners {
        keys::profile_changed(app, &owner, profile);
    }
}

/// Bump `owner`'s revision and tell everyone, after the caller's changes.
async fn changed(app: &App, mut tx: crate::store::WriteTx, owner: &[u8]) -> ApiResult<()> {
    query("UPDATE members SET guestbook_rev = guestbook_rev + 1 WHERE person_id = ?")
        .bind(owner)
        .execute(&mut *tx)
        .await?;
    let profile = metadata::profile(&mut tx, owner).await?;
    tx.commit().await?;
    keys::profile_changed(app, owner, profile);
    Ok(())
}

/// The notes in `owner`'s guestbook the actor may see: shown ones, unless it is off, plus
/// waiting ones for the owner and each waiting note's writer.
pub async fn list(
    State(app): State<App>,
    headers: HeaderMap,
    Path(owner): Path<String>,
) -> ApiResult<Json<Vec<Note>>> {
    let owner = decode::<32>(&owner)?;
    let (mut tx, actor) = authenticate_read(&app, &headers).await?;
    let mode = owner_mode(&mut tx, &owner).await?;
    let is_owner = actor.person == owner;
    let rows: Vec<Row> = query_as(
        "SELECT writer_id, note_ct, written_at, approved, writer_device, certificate, signature
         FROM guestbook_notes
         WHERE owner_id = ? AND (approved OR written_at > ?)
           AND (? OR writer_id = ? OR (approved AND ?))
         ORDER BY written_at DESC, writer_id",
    )
    .bind(owner.as_slice())
    .bind(actor.at - WAITING_SECONDS)
    .bind(is_owner)
    .bind(actor.person.as_slice())
    .bind(mode != Mode::Off)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(
        rows.into_iter()
            .map(|row| Note {
                writer: encode(&row.writer_id),
                note_ct: encode(&row.note_ct),
                written_at: row.written_at,
                approved: row.approved,
                writer_device: encode(&row.writer_device),
                certificate: encode(&row.certificate),
                signature: encode(&row.signature),
            })
            .collect(),
    ))
}

#[derive(sqlx::FromRow)]
struct Row {
    writer_id: Vec<u8>,
    note_ct: Vec<u8>,
    written_at: i64,
    approved: bool,
    writer_device: Vec<u8>,
    certificate: Vec<u8>,
    signature: Vec<u8>,
}

#[derive(Deserialize)]
pub struct NewNote {
    /// `Metadata::GuestbookNote` under owner || writer.
    note_ct: String,
    /// The writer device's signature over the placed note (`guestbook::signed`).
    signature: String,
}

/// Write or replace the actor's note in `owner`'s guestbook. With approval on, a new or
/// changed note waits for the owner again.
pub async fn write(
    State(app): State<App>,
    headers: HeaderMap,
    Path(owner): Path<String>,
    body: Result<Json<NewNote>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let NewNote { note_ct, signature } = payload(body)?;
    let owner = decode::<32>(&owner)?;
    let (mut tx, actor) = authenticate(&app, &headers).await?;
    if actor.person == owner {
        return Err(ApiError::bad_request("own_guestbook"));
    }
    app.limits.check(&actor, limits::Action::Post)?;
    timeouts::refuse(&mut tx, &actor.person).await?;
    let mode = owner_mode(&mut tx, &owner).await?;
    let approved = match mode {
        Mode::Open => true,
        Mode::Approve => false,
        Mode::Off | Mode::Unknown => return Err(ApiError::forbidden("guestbook_off")),
    };
    let epoch = keys::space_epoch(&mut tx, &app).await?;
    let note = metadata::checked(Metadata::GuestbookNote, epoch, note_ct)?;
    // Signed by the device signed in, so nobody else holding the space key can write as
    // this member, and apps check the same signature against its certificate.
    let invalid_device = || ApiError::internal("invalid_stored_device");
    let device: [u8; 32] = (actor.device.as_slice().try_into()).map_err(|_| invalid_device())?;
    let signer = VerifyingKey::from_bytes(&device).map_err(|_| invalid_device())?;
    let signature = decode_bytes(&signature)?;
    let server_id = keys::space(&app).id;
    notes::verify(
        &signer,
        &server_id,
        &owner,
        &actor.person,
        &note,
        &signature,
    )
    .map_err(|_| ApiError::bad_request("invalid_note_signature"))?;
    let certificate: Vec<u8> = query_scalar(
        "SELECT certificate FROM member_devices WHERE device_id = ? AND person_id = ?",
    )
    .bind(&actor.device)
    .bind(actor.person.as_slice())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(ApiError::forbidden("device_certificate_required"))?;
    expire(&mut tx, actor.at).await?;
    let (shown, waiting) = counts(&mut tx, &owner, &actor.person).await?;
    if (approved && shown >= MAX_SHOWN) || (!approved && waiting >= MAX_WAITING) {
        return Err(keys::conflict("guestbook_full"));
    }
    query(
        "INSERT INTO guestbook_notes (owner_id, writer_id, note_ct, written_at, approved,
            writer_device, certificate, signature)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (owner_id, writer_id) DO UPDATE SET note_ct = excluded.note_ct,
            written_at = excluded.written_at, approved = excluded.approved,
            writer_device = excluded.writer_device, certificate = excluded.certificate,
            signature = excluded.signature",
    )
    .bind(owner.as_slice())
    .bind(actor.person.as_slice())
    .bind(note)
    .bind(actor.at)
    .bind(approved)
    .bind(device.as_slice())
    .bind(certificate)
    .bind(signature)
    .execute(&mut *tx)
    .await?;
    changed(&app, tx, &owner).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Whether the actor may remove `writer`'s note from `owner`'s guestbook, and whether it
/// is a moderator's removal (audited).
async fn may_remove(
    db: &mut SqliteConnection,
    actor: &Actor,
    owner: &[u8],
    writer: &[u8],
) -> ApiResult<bool> {
    if actor.person == owner || actor.person == writer {
        return Ok(false);
    }
    roles::authority(db, &actor.person)
        .await?
        .require(Permission::DeleteMessages)?;
    Ok(true)
}

/// Remove a note: the writer withdraws it, the owner deletes it, or a moderator removes it.
pub async fn remove(
    State(app): State<App>,
    headers: HeaderMap,
    Path((owner, writer)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let (owner, writer) = (decode::<32>(&owner)?, decode::<32>(&writer)?);
    let (mut tx, actor) = authenticate(&app, &headers).await?;
    app.limits.check(&actor, limits::Action::Delete)?;
    let moderated = may_remove(&mut tx, &actor, &owner, &writer).await?;
    // Moderators see what members see: no waiting notes, nothing in a guestbook that's off.
    if moderated {
        let approved: Option<bool> = query_scalar(
            "SELECT approved FROM guestbook_notes WHERE owner_id = ? AND writer_id = ?",
        )
        .bind(owner.as_slice())
        .bind(writer.as_slice())
        .fetch_optional(&mut *tx)
        .await?;
        let off = owner_mode(&mut tx, &owner).await? == Mode::Off;
        if approved != Some(true) || off {
            return Err(ApiError::not_found("note_not_found"));
        }
    }
    let removed = query("DELETE FROM guestbook_notes WHERE owner_id = ? AND writer_id = ?")
        .bind(owner.as_slice())
        .bind(writer.as_slice())
        .execute(&mut *tx)
        .await?;
    if removed.rows_affected() == 0 {
        return Err(ApiError::not_found("note_not_found"));
    }
    if moderated {
        // Whose note in whose guestbook, never what it said.
        audit_details(
            &mut tx,
            &actor.person,
            "guestbook_note_removed",
            Some(&writer),
            None,
            Some(serde_json::json!({ "owner": encode(&owner) })),
            actor.at,
        )
        .await?;
    }
    changed(&app, tx, &owner).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    signature: String,
}

/// Show a waiting note in the actor's own guestbook: the one the owner read, named by its
/// signature, so a note replaced in the meantime stays waiting (`409 note_changed`).
pub async fn approve(
    State(app): State<App>,
    headers: HeaderMap,
    Path(writer): Path<String>,
    body: Result<Json<Approval>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let writer = decode::<32>(&writer)?;
    let approval = payload(body)?;
    let signature = decode_bytes(&approval.signature)
        .ok()
        .filter(|bytes| bytes.len() == notes::SIGNATURE_BYTES)
        .ok_or(ApiError::bad_request("invalid_note_signature"))?;
    let (mut tx, actor) = authenticate(&app, &headers).await?;
    app.limits.check(&actor, limits::Action::Post)?;
    expire(&mut tx, actor.at).await?;
    let (shown, _) = counts(&mut tx, &actor.person, &writer).await?;
    if shown >= MAX_SHOWN {
        return Err(keys::conflict("guestbook_full"));
    }
    let waiting: Option<Vec<u8>> = query_scalar(
        "SELECT signature FROM guestbook_notes
         WHERE owner_id = ? AND writer_id = ? AND NOT approved",
    )
    .bind(actor.person.as_slice())
    .bind(writer.as_slice())
    .fetch_optional(&mut *tx)
    .await?;
    match waiting {
        None => return Err(ApiError::not_found("note_not_found")),
        Some(stored) if stored != signature => return Err(keys::conflict("note_changed")),
        Some(_) => {}
    }
    query(
        "UPDATE guestbook_notes SET approved = TRUE
         WHERE owner_id = ? AND writer_id = ? AND signature = ?",
    )
    .bind(actor.person.as_slice())
    .bind(writer.as_slice())
    .bind(&signature)
    .execute(&mut *tx)
    .await?;
    changed(&app, tx, &actor.person).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// A guestbook at a glance from its stored mode, revision and shown count.
pub fn state(stored: &str, rev: i64, shown: i64) -> rusttalk_core::guestbook::State {
    rusttalk_core::guestbook::State {
        mode: mode(stored),
        shown: u32::try_from(shown).unwrap_or(0),
        rev,
    }
}

#[cfg(test)]
mod tests;
