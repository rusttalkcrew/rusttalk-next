use super::*;
use crate::testing::{app, as_person, person};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::json;

/// Each person's device key: the server checks notes against the device signed in.
fn device(who: u8) -> SigningKey {
    SigningKey::from_bytes(&[who; 32])
}

/// A server of `people` with a space key epoch and a device for each, so notes can be
/// checked. The server keeps certificates for apps without reading them.
async fn server(dir: &std::path::Path, people: u8) -> anyhow::Result<App> {
    let app = app(dir, people).await?;
    let mut db = app.db.acquire().await?;
    keys::init_space(&mut db, &keys::space(&app).id).await?;
    query("INSERT INTO key_epochs (scope_id, epoch, commitment) VALUES (?, 1, zeroblob(32))")
        .bind(encode(&keys::space(&app).id))
        .execute(&mut *db)
        .await?;
    for who in 1..=people {
        let key = device(who).verifying_key().to_bytes();
        query("UPDATE sessions SET device_id = ? WHERE person_id = ?")
            .bind(key.as_slice())
            .bind(person(who))
            .execute(&mut *db)
            .await?;
        query("INSERT INTO member_devices (device_id, person_id, certificate) VALUES (?, ?, ?)")
            .bind(key.as_slice())
            .bind(person(who))
            .bind(vec![who])
            .execute(&mut *db)
            .await?;
    }
    Ok(app)
}

/// `signer`'s signature over `writer`'s note for `owner`.
fn signature(app: &App, signer: u8, writer: u8, owner: u8, note_ct: &str) -> String {
    let id = |who: u8| [who; 32];
    let key = device(signer);
    let public = key.verifying_key().to_bytes();
    let note = decode_bytes(note_ct).unwrap();
    let server = keys::space(app).id;
    let signed = notes::signed(&server, &id(owner), &id(writer), &public, &note)
        .unwrap_or_else(|_| note.clone());
    encode(&key.sign(&signed).to_bytes())
}

/// Ciphertext the server accepts for epoch 1: it never sees inside.
fn sealed(byte: u8) -> String {
    let mut bytes = 1i64.to_be_bytes().to_vec();
    bytes.extend([byte; 60]);
    encode(&bytes)
}

async fn put(app: &App, writer: u8, owner: u8, note_ct: String) -> ApiResult<StatusCode> {
    let signature = signature(app, writer, writer, owner, &note_ct);
    put_signed(app, writer, owner, note_ct, signature).await
}

async fn put_signed(
    app: &App,
    writer: u8,
    owner: u8,
    note_ct: String,
    signature: String,
) -> ApiResult<StatusCode> {
    let body = Ok(Json(NewNote { note_ct, signature }));
    write(
        State(app.clone()),
        as_person(writer),
        Path(encode(&person(owner))),
        body,
    )
    .await
}

/// Who wrote the notes `reader` sees in `owner`'s guestbook, and whether each shows.
async fn seen(app: &App, reader: u8, owner: u8) -> anyhow::Result<Vec<(u8, bool)>> {
    let notes = list(
        State(app.clone()),
        as_person(reader),
        Path(encode(&person(owner))),
    )
    .await?;
    Ok(notes
        .0
        .iter()
        .map(|note| (decode::<32>(&note.writer).unwrap()[0], note.approved))
        .collect())
}

async fn set_mode(app: &App, who: u8, mode: &str) -> ApiResult<StatusCode> {
    let body = serde_json::from_value(json!({ "guestbook_mode": mode })).unwrap();
    metadata::update_profile(State(app.clone()), as_person(who), Ok(Json(body))).await
}

async fn glance(app: &App, owner: u8) -> anyhow::Result<rusttalk_core::guestbook::State> {
    let mut db = app.db.acquire().await?;
    let profile = metadata::profile(&mut db, &person(owner)).await?.unwrap();
    Ok(profile.guestbook.unwrap())
}

/// Approve the waiting note `owner` would see from `writer`, as stored now.
async fn approve_as(app: &App, owner: u8, writer: u8) -> ApiResult<StatusCode> {
    let stored: Option<Vec<u8>> =
        query_scalar("SELECT signature FROM guestbook_notes WHERE owner_id = ? AND writer_id = ?")
            .bind(person(owner))
            .bind(person(writer))
            .fetch_optional(&app.db)
            .await?;
    let signature = encode(&stored.unwrap_or_else(|| vec![0; notes::SIGNATURE_BYTES]));
    approve_signed(app, owner, writer, signature).await
}

async fn approve_signed(
    app: &App,
    owner: u8,
    writer: u8,
    signature: String,
) -> ApiResult<StatusCode> {
    approve(
        State(app.clone()),
        as_person(owner),
        Path(encode(&person(writer))),
        Ok(Json(Approval { signature })),
    )
    .await
}

#[tokio::test]
async fn waiting_notes_show_only_to_owner_and_writer_until_approved() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let app = server(dir.path(), 4).await?;
    let mut events = app.changes.subscribe();
    assert_eq!(put(&app, 2, 3, sealed(1)).await?, StatusCode::NO_CONTENT);
    assert!(events.try_recv().is_ok(), "apps hear of it at once");
    assert_eq!(seen(&app, 4, 3).await?, []);
    assert_eq!(seen(&app, 2, 3).await?, [(2, false)]);
    assert_eq!(seen(&app, 3, 3).await?, [(2, false)]);
    let before = glance(&app, 3).await?;
    assert_eq!((before.mode, before.shown), (Mode::Approve, 0));

    // Only the owner approves: the route takes the guestbook from who is signed in.
    assert_eq!(
        approve_as(&app, 4, 2).await.unwrap_err().code,
        "note_not_found"
    );
    assert_eq!(approve_as(&app, 3, 2).await?, StatusCode::NO_CONTENT);
    assert_eq!(seen(&app, 4, 3).await?, [(2, true)]);
    let after = glance(&app, 3).await?;
    assert_eq!(after.shown, 1);
    assert!(after.rev > before.rev);

    // Changing an approved note sends it back for approval.
    put(&app, 2, 3, sealed(2)).await?;
    assert_eq!(seen(&app, 4, 3).await?, []);

    // Open shows notes at once; off hides them from all but the owner and stops writing.
    set_mode(&app, 3, "open").await?;
    put(&app, 4, 3, sealed(3)).await?;
    assert_eq!(seen(&app, 1, 3).await?, [(4, true)]);
    set_mode(&app, 3, "off").await?;
    assert_eq!(seen(&app, 1, 3).await?, []);
    assert_eq!(glance(&app, 3).await?.shown, 0);
    assert_eq!(seen(&app, 3, 3).await?.len(), 2);
    let off = put(&app, 1, 3, sealed(4)).await.unwrap_err();
    assert_eq!(off.code, "guestbook_off");
    Ok(())
}

#[tokio::test]
async fn bad_writes_are_refused() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let app = server(dir.path(), 3).await?;
    let code = |result: ApiResult<StatusCode>| result.unwrap_err().code;
    assert_eq!(code(put(&app, 2, 2, sealed(1)).await), "own_guestbook");
    assert_eq!(code(put(&app, 2, 9, sealed(1)).await), "member_not_found");
    let tiny = encode(&1i64.to_be_bytes());
    assert_eq!(code(put(&app, 2, 3, tiny).await), "invalid_metadata");
    let huge = encode(&[1i64.to_be_bytes().to_vec(), vec![0; 4096]].concat());
    assert_eq!(code(put(&app, 2, 3, huge).await), "invalid_metadata");
    let mut stale = 2i64.to_be_bytes().to_vec();
    stale.extend([0; 60]);
    assert_eq!(
        code(put(&app, 2, 3, encode(&stale)).await),
        "metadata_epoch_changed"
    );
    assert_eq!(
        code(set_mode(&app, 3, "unknown").await),
        "invalid_guestbook_mode"
    );
    query("INSERT INTO timeouts (person_id, ends_at) VALUES (?, ?)")
        .bind(person(2))
        .bind(i64::MAX)
        .execute(&app.db)
        .await?;
    assert_eq!(code(put(&app, 2, 3, sealed(1)).await), "timed_out");
    Ok(())
}

#[tokio::test]
async fn guestbooks_hold_twenty_shown_and_twenty_waiting_notes() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let app = server(dir.path(), 43).await?;
    let full = |result: ApiResult<StatusCode>| result.unwrap_err().code == "guestbook_full";
    for writer in 2..=21 {
        put(&app, writer, 1, sealed(writer)).await?;
    }
    assert!(full(put(&app, 22, 1, sealed(0)).await));
    // Someone already waiting may still change their note.
    put(&app, 21, 1, sealed(0)).await?;
    for writer in 2..=21 {
        approve_as(&app, 1, writer).await?;
    }
    set_mode(&app, 1, "open").await?;
    assert!(full(put(&app, 22, 1, sealed(0)).await));
    set_mode(&app, 1, "approve").await?;
    for writer in 22..=41 {
        put(&app, writer, 1, sealed(writer)).await?;
    }
    assert!(full(put(&app, 42, 1, sealed(0)).await));
    assert!(full(approve_as(&app, 1, 22).await));
    Ok(())
}

#[tokio::test]
async fn writers_owners_and_moderators_remove_notes() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let app = server(dir.path(), 5).await?;
    query("INSERT INTO member_roles (person_id, role_id) VALUES (?, 'moderator')")
        .bind(person(5))
        .execute(&app.db)
        .await?;
    set_mode(&app, 1, "open").await?;
    for writer in [2, 3, 4] {
        put(&app, writer, 1, sealed(writer)).await?;
    }
    let remove_as = |who: u8, writer: u8| {
        remove(
            State(app.clone()),
            as_person(who),
            Path((encode(&person(1)), encode(&person(writer)))),
        )
    };
    assert_eq!(remove_as(3, 2).await.unwrap_err().code, "permission_denied");
    remove_as(2, 2).await?;
    remove_as(1, 3).await?;
    remove_as(5, 4).await?;
    assert_eq!(remove_as(5, 4).await.unwrap_err().code, "note_not_found");
    assert_eq!(seen(&app, 1, 1).await?, []);
    let audited: Vec<(String, Vec<u8>)> =
        query_as("SELECT action, target_person_id FROM audit_log WHERE action LIKE 'guestbook%'")
            .fetch_all(&app.db)
            .await?;
    assert_eq!(audited, [("guestbook_note_removed".into(), person(4))]);
    Ok(())
}

#[tokio::test]
async fn waiting_notes_expire_and_notes_leave_with_their_people() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let app = server(dir.path(), 4).await?;
    put(&app, 2, 1, sealed(2)).await?;
    put(&app, 3, 1, sealed(3)).await?;
    query("UPDATE guestbook_notes SET written_at = written_at - ? WHERE writer_id = ?")
        .bind(WAITING_SECONDS)
        .bind(person(2))
        .execute(&app.db)
        .await?;
    assert_eq!(seen(&app, 1, 1).await?, [(3, false)]);
    put(&app, 4, 1, sealed(4)).await?;
    let stored: i64 = query_scalar("SELECT COUNT(*) FROM guestbook_notes")
        .fetch_one(&app.db)
        .await?;
    assert_eq!(stored, 2, "the expired note is gone, not just hidden");
    crate::members::leave(State(app.clone()), as_person(3)).await?;
    assert_eq!(seen(&app, 1, 1).await?, [(4, false)]);
    Ok(())
}

#[tokio::test]
async fn notes_carry_their_writers_device_signature() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let app = server(dir.path(), 3).await?;
    set_mode(&app, 1, "open").await?;
    let code = |result: ApiResult<StatusCode>| result.unwrap_err().code;
    // Signed by someone else's device, for another guestbook, or not at all.
    let note = sealed(2);
    let other = signature(&app, 3, 2, 1, &note);
    assert_eq!(
        code(put_signed(&app, 2, 1, note.clone(), other).await),
        "invalid_note_signature"
    );
    let elsewhere = signature(&app, 2, 2, 3, &note);
    assert_eq!(
        code(put_signed(&app, 2, 1, note.clone(), elsewhere).await),
        "invalid_note_signature"
    );
    let short = encode(&[0; 12]);
    assert_eq!(
        code(put_signed(&app, 2, 1, note.clone(), short).await),
        "invalid_note_signature"
    );
    // A device the server has no certificate for can't write either.
    query("DELETE FROM member_devices WHERE person_id = ?")
        .bind(person(3))
        .execute(&app.db)
        .await?;
    assert_eq!(
        code(put(&app, 3, 1, sealed(3)).await),
        "device_certificate_required"
    );

    put(&app, 2, 1, note.clone()).await?;
    let listed = list(State(app.clone()), as_person(1), Path(encode(&person(1)))).await?;
    let [listed] = listed.0.as_slice() else {
        panic!("one note");
    };
    assert_eq!(listed.note_ct, note);
    assert_eq!(
        decode_bytes(&listed.writer_device)?,
        device(2).verifying_key().to_bytes()
    );
    assert_eq!(decode_bytes(&listed.certificate)?, [2]);
    assert_eq!(listed.signature, signature(&app, 2, 2, 1, &note));
    Ok(())
}

#[tokio::test]
async fn moderators_cant_reach_waiting_notes_or_a_guestbook_that_is_off() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let app = server(dir.path(), 4).await?;
    query("INSERT INTO member_roles (person_id, role_id) VALUES (?, 'moderator')")
        .bind(person(4))
        .execute(&app.db)
        .await?;
    let remove_as = |who: u8, writer: u8| {
        remove(
            State(app.clone()),
            as_person(who),
            Path((encode(&person(1)), encode(&person(writer)))),
        )
    };
    // A waiting note answers like no note, so its existence doesn't leak.
    put(&app, 2, 1, sealed(2)).await?;
    assert_eq!(remove_as(4, 2).await.unwrap_err().code, "note_not_found");
    approve_as(&app, 1, 2).await?;
    set_mode(&app, 1, "off").await?;
    assert_eq!(remove_as(4, 2).await.unwrap_err().code, "note_not_found");
    set_mode(&app, 1, "approve").await?;
    remove_as(4, 2).await?;
    Ok(())
}

#[tokio::test]
async fn guestbooks_refresh_when_a_writer_leaves_or_is_banned() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let app = server(dir.path(), 4).await?;
    set_mode(&app, 1, "open").await?;
    put(&app, 3, 1, sealed(3)).await?;
    put(&app, 3, 2, sealed(3)).await?;
    let (one, two) = (glance(&app, 1).await?.rev, glance(&app, 2).await?.rev);
    let untouched = glance(&app, 4).await?.rev;
    crate::members::leave(State(app.clone()), as_person(3)).await?;
    assert!(glance(&app, 1).await?.rev > one);
    assert!(glance(&app, 2).await?.rev > two);
    assert_eq!(glance(&app, 4).await?.rev, untouched);
    assert_eq!(glance(&app, 1).await?.shown, 0);
    Ok(())
}

#[tokio::test]
async fn approving_shows_only_the_note_the_owner_read() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let app = server(dir.path(), 3).await?;
    let code = |result: ApiResult<StatusCode>| result.unwrap_err().code;
    let read = sealed(1);
    put(&app, 2, 1, read.clone()).await?;
    let seen_signature = signature(&app, 2, 2, 1, &read);
    // The writer swaps the text while the owner is reading it.
    put(&app, 2, 1, sealed(9)).await?;
    assert_eq!(
        code(approve_signed(&app, 1, 2, seen_signature).await),
        "note_changed"
    );
    assert_eq!(seen(&app, 3, 1).await?, []);
    assert_eq!(
        code(approve_signed(&app, 1, 2, encode(&[0; 12])).await),
        "invalid_note_signature"
    );
    assert_eq!(
        code(approve_signed(&app, 1, 3, encode(&[0; 64])).await),
        "note_not_found"
    );
    let current = signature(&app, 2, 2, 1, &sealed(9));
    assert_eq!(
        approve_signed(&app, 1, 2, current.clone()).await?,
        StatusCode::NO_CONTENT
    );
    assert_eq!(seen(&app, 3, 1).await?, [(2, true)]);
    // Approving again finds nothing waiting.
    assert_eq!(
        code(approve_signed(&app, 1, 2, current).await),
        "note_not_found"
    );
    Ok(())
}

#[tokio::test]
async fn a_revoked_device_takes_its_notes_along() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let app = server(dir.path(), 3).await?;
    set_mode(&app, 1, "open").await?;
    set_mode(&app, 3, "open").await?;
    put(&app, 2, 1, sealed(1)).await?;
    put(&app, 2, 3, sealed(2)).await?;
    put(&app, 3, 1, sealed(3)).await?;
    let before = (glance(&app, 1).await?, glance(&app, 3).await?);
    let mut tx = app.db.begin().await?;
    let other = device(9).verifying_key().to_bytes();
    let untouched = device_revoked(&mut tx, &person(2), &other).await?;
    assert!(
        untouched.is_empty(),
        "another device's revocation keeps the notes"
    );
    let key = device(2).verifying_key().to_bytes();
    let changed = device_revoked(&mut tx, &person(2), &key).await?;
    tx.commit().await?;
    let mut owners: Vec<u8> = changed.iter().map(|(owner, _)| owner[0]).collect();
    owners.sort_unstable();
    assert_eq!(owners, [1, 3]);
    assert_eq!(seen(&app, 1, 1).await?, [(3, true)]);
    assert_eq!(seen(&app, 3, 3).await?, []);
    let after = (glance(&app, 1).await?, glance(&app, 3).await?);
    assert_eq!((after.0.shown, after.1.shown), (1, 0));
    assert!(after.0.rev > before.0.rev && after.1.rev > before.1.rev);
    Ok(())
}

#[tokio::test]
async fn revoking_a_device_removes_its_notes_and_tells_the_owners() -> anyhow::Result<()> {
    use rusttalk_core::identity::{DeviceIdentity, revoke_device};
    let dir = tempfile::tempdir()?;
    let app = server(dir.path(), 2).await?;
    let (words, identity) = DeviceIdentity::create("test").unwrap();
    let me = *identity.certificate.person_id();
    let (_, lost) = DeviceIdentity::create("lost").unwrap();
    let lost = lost.certificate.signing_key().to_bytes();
    query("INSERT INTO members (person_id, joined_at) VALUES (?, 0)")
        .bind(me.as_slice())
        .execute(&app.db)
        .await?;
    query("INSERT INTO sessions (token_hash, person_id, device_id, ip, expires_at, session_id) VALUES (?, ?, X'09', '192.0.2.1', ?, X'09')")
        .bind(crate::store::hash(&[9; 32]).as_slice()).bind(me.as_slice()).bind(i64::MAX).execute(&app.db).await?;
    // One note from the lost device, one from another device of mine.
    for (owner, device) in [(person(1), lost.to_vec()), (person(2), vec![6; 32])] {
        query("INSERT INTO guestbook_notes VALUES (?, ?, X'00', ?, X'00', X'00', 0, TRUE)")
            .bind(owner)
            .bind(me.as_slice())
            .bind(device)
            .execute(&app.db)
            .await?;
    }
    let before = (glance(&app, 1).await?.rev, glance(&app, 2).await?.rev);
    let mut events = app.changes.subscribe();
    let record = revoke_device(&words, &me, lost).unwrap().to_bytes();
    let mut headers = as_person(9);
    headers.insert(
        "authorization",
        format!("Bearer {}", encode(&[9; 32])).parse().unwrap(),
    );
    let body = serde_json::from_value(json!({ "record": encode(&record) }))?;
    crate::auth::revoke(State(app.clone()), headers, Ok(Json(body))).await?;
    let left: Vec<Vec<u8>> = query_scalar("SELECT owner_id FROM guestbook_notes")
        .fetch_all(&app.db)
        .await?;
    assert_eq!(left, [person(2)]);
    let after = (glance(&app, 1).await?, glance(&app, 2).await?.rev);
    assert!(after.0.rev > before.0 && after.0.shown == 0);
    assert_eq!(after.1, before.1, "the other device's note stays as it was");
    assert!(events.try_recv().is_ok(), "apps hear of it");
    Ok(())
}
