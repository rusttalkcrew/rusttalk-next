//! Uploaded profile banner pictures (#813). Apps re-encode the picture and seal it with
//! the space key like an avatar, so the server only keeps ciphertext and its hash.

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
};
use rusttalk_core::{
    auth::{decode_bytes, encode},
    keys::Metadata,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::query_scalar;

use crate::{
    ApiError, ApiResult, App,
    auth::{authenticate, authenticate_read},
    keys, limits,
    metadata::{checked, picture_hash, profile},
    payload,
    store::WriteTx,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upload {
    banner_picture_ct: String,
}

pub async fn get(
    State(app): State<App>,
    headers: HeaderMap,
    Path(person): Path<String>,
) -> ApiResult<Json<Value>> {
    let person = decode_bytes(&person)?;
    let (mut tx, _) = authenticate_read(&app, &headers).await?;
    let picture: Option<Option<Vec<u8>>> =
        query_scalar("SELECT banner_picture_ct FROM members WHERE person_id = ?")
            .bind(person)
            .fetch_optional(&mut *tx)
            .await?;
    tx.commit().await?;
    let picture = picture
        .flatten()
        .ok_or_else(|| ApiError::not_found("banner_picture_not_found"))?;
    Ok(Json(json!({ "banner_picture_ct": encode(&picture) })))
}

pub async fn set(
    State(app): State<App>,
    headers: HeaderMap,
    body: Result<Json<Upload>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let Upload { banner_picture_ct } = payload(body)?;
    let (mut tx, actor) = authenticate(&app, &headers).await?;
    app.limits.check(&actor, limits::Action::Upload)?;
    let epoch = keys::space_epoch(&mut tx, &app).await?;
    let picture = checked(Metadata::BannerPicture, epoch, banner_picture_ct)?;
    store(tx, &app, &actor.person, Some(&picture)).await
}

pub async fn clear(State(app): State<App>, headers: HeaderMap) -> ApiResult<StatusCode> {
    let (tx, actor) = authenticate(&app, &headers).await?;
    app.limits.check(&actor, limits::Action::Delete)?;
    store(tx, &app, &actor.person, None).await
}

/// Replace or delete `person`'s picture and tell everyone, if it changed.
pub(crate) async fn store(
    mut tx: WriteTx,
    app: &App,
    person: &[u8; 32],
    picture: Option<&[u8]>,
) -> ApiResult<StatusCode> {
    let hash = picture.map(picture_hash);
    let changed = sqlx::query(
        "UPDATE members SET banner_picture_ct = ?, banner_picture_hash = ?
         WHERE person_id = ? AND banner_picture_hash IS NOT ?",
    )
    .bind(picture)
    .bind(hash.as_deref())
    .bind(person.as_slice())
    .bind(hash.as_deref())
    .execute(&mut *tx)
    .await?
    .rows_affected()
        != 0;
    let profile = if changed {
        profile(&mut tx, person).await?
    } else {
        None
    };
    tx.commit().await?;
    if changed {
        keys::profile_changed(app, person, profile);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{app, as_person, person};
    use rusttalk_core::keys::{Event, IMAGE_CIPHERTEXT};
    use sqlx::query;

    async fn space(app: &App) -> anyhow::Result<[u8; 32]> {
        let server = keys::space(app).id;
        let mut conn = app.db.acquire().await?;
        keys::init_space(&mut conn, &server).await?;
        query("INSERT INTO key_epochs (scope_id, epoch, commitment) VALUES (?, 1, zeroblob(32))")
            .bind(encode(&server))
            .execute(&mut *conn)
            .await?;
        Ok(server)
    }

    fn upload(ct: &str) -> Result<Json<Upload>, JsonRejection> {
        Ok(Json(
            serde_json::from_value(json!({ "banner_picture_ct": ct })).unwrap(),
        ))
    }

    #[tokio::test]
    async fn a_member_sets_replaces_and_removes_their_banner_picture() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let app = app(dir.path(), 2).await?;
        let server = space(&app).await?;
        let key = rusttalk_core::keys::random_key()?;
        let seal = |clear: &[u8]| {
            encode(
                &Metadata::BannerPicture
                    .seal(&server, &person(2), 1, &key, clear)
                    .unwrap(),
            )
        };
        let get_as = |who, whose| {
            get(
                State(app.clone()),
                as_person(who),
                Path(encode(&person(whose))),
            )
        };
        assert_eq!(
            get_as(1, 2).await.unwrap_err().code,
            "banner_picture_not_found"
        );
        let mut changes = app.changes.subscribe();
        let first = seal(b"synthetic banner");
        assert_eq!(
            set(State(app.clone()), as_person(2), upload(&first)).await?,
            StatusCode::NO_CONTENT
        );
        assert_eq!(get_as(1, 2).await?.0["banner_picture_ct"], first);
        // Peers learn the new hash inline, so they fetch the picture once.
        let Ok(crate::Change::Update(notice)) = changes.try_recv() else {
            panic!("expected a profile notice");
        };
        let rusttalk_core::presence::Update::Event(Event::MemberChanged {
            profile: Some(profile),
            ..
        }) = &notice.update
        else {
            panic!("expected a profile notice");
        };
        let hash = profile.banner_picture_hash.clone().unwrap();
        let roster = crate::metadata::members(State(app.clone()), as_person(1))
            .await?
            .0;
        let listed = serde_json::to_value(&roster)?;
        assert!(
            listed
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["banner_picture_hash"] == hash)
        );
        assert!(
            listed
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["banner_picture_hash"].is_null())
        );
        // The same picture again changes nothing and tells nobody.
        set(State(app.clone()), as_person(2), upload(&first)).await?;
        assert!(changes.try_recv().is_err());
        let second = seal(b"another banner");
        set(State(app.clone()), as_person(2), upload(&second)).await?;
        assert_eq!(get_as(2, 2).await?.0["banner_picture_ct"], second);
        assert!(changes.try_recv().is_ok());
        // Removing deletes it, not just hides it.
        clear(State(app.clone()), as_person(2)).await?;
        assert_eq!(
            get_as(1, 2).await.unwrap_err().code,
            "banner_picture_not_found"
        );
        let stored: Option<Vec<u8>> =
            query_scalar("SELECT banner_picture_ct FROM members WHERE person_id = ?")
                .bind(person(2))
                .fetch_one(&app.db)
                .await?;
        assert_eq!(stored, None);
        assert!(changes.try_recv().is_ok());
        clear(State(app.clone()), as_person(2)).await?;
        assert!(changes.try_recv().is_err());
        assert_eq!(
            get_as(1, 9).await.unwrap_err().code,
            "banner_picture_not_found"
        );
        Ok(())
    }

    #[tokio::test]
    async fn bad_banner_pictures_are_refused() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let app = app(dir.path(), 2).await?;
        let server = space(&app).await?;
        let key = rusttalk_core::keys::random_key()?;
        let code = |body| {
            let app = app.clone();
            async move { set(State(app), as_person(2), body).await.unwrap_err().code }
        };
        assert_eq!(code(upload("not base64!")).await, "invalid_encoding");
        assert_eq!(code(upload(&encode(&[1; 8]))).await, "invalid_metadata");
        let too_big = [1u8; IMAGE_CIPHERTEXT + 1];
        let mut too_big = too_big.to_vec();
        too_big[..8].copy_from_slice(&1i64.to_be_bytes());
        assert_eq!(code(upload(&encode(&too_big))).await, "invalid_metadata");
        let old = Metadata::BannerPicture.seal(&server, &person(2), 2, &key, b"x")?;
        assert_eq!(code(upload(&encode(&old))).await, "metadata_epoch_changed");
        let extra = serde_json::from_value::<Upload>(json!({"banner_picture_ct": "", "x": 1}));
        assert!(extra.is_err());
        let stored: Option<Vec<u8>> =
            query_scalar("SELECT banner_picture_ct FROM members WHERE person_id = ?")
                .bind(person(2))
                .fetch_one(&app.db)
                .await?;
        assert_eq!(stored, None);
        Ok(())
    }

    #[tokio::test]
    async fn leaving_takes_the_banner_picture_along() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let app = app(dir.path(), 2).await?;
        let server = space(&app).await?;
        let key = rusttalk_core::keys::random_key()?;
        let ct = Metadata::BannerPicture.seal(&server, &person(2), 1, &key, b"banner")?;
        set(State(app.clone()), as_person(2), upload(&encode(&ct))).await?;
        crate::members::leave(State(app.clone()), as_person(2)).await?;
        let left: i64 =
            query_scalar("SELECT COUNT(*) FROM members WHERE banner_picture_ct IS NOT NULL")
                .fetch_one(&app.db)
                .await?;
        assert_eq!(left, 0);
        Ok(())
    }
}
