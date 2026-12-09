//! The server's names, channels, members and permissions, decrypted for the UI.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use anyhow::{Context, Result};
use eframe::egui::ColorImage;
use reqwest::{Method, StatusCode};
use rusttalk_core::{
    auth::{decode, encode},
    client::{
        Catalog, Channel as WireChannel, FileClient, KeyClient, decode_banner_first_frame,
        decode_banner_picture, decode_profile_first_frame,
    },
    identity::fingerprint,
    keys::{MemberProfile, Metadata, Part},
    presence::{Presence, Status},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use rusttalk_core::client::voice::{DEFAULT_AUDIO_KBPS, MAX_AUDIO_KBPS};

use super::{Ctx, State, Update, leave_voice, now, recent::Store};
use crate::server::{
    BannerPicture, Body, Calendar, Category, Channel, CustomEmoji, Device, Directory, Dm,
    EmojiPack, Id, Member, Msg, Perms, Picture, Role, SystemMessages, member_name,
    parse_role_display,
};

pub(super) async fn get(client: &KeyClient<'_>, path: &str) -> Result<Value> {
    Ok(client
        .request(Method::GET, path)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

/// Save a channel order, or return false if the server lacks the endpoint.
/// Everything this person can't see keeps its place.
pub(super) async fn save_order(client: &KeyClient<'_>, shown: &[(Id, Vec<Id>)]) -> Result<bool> {
    let id = |value: &Value| -> Result<Id> { Ok(decode(value.as_str().context("missing ID")?)?) };
    let categories = get(client, "/v1/categories").await?;
    let categories: Vec<Id> = (categories.as_array().into_iter().flatten())
        .map(|category| id(&category["id"]))
        .collect::<Result<_>>()?;
    let channels = get(client, "/v1/channels").await?;
    let channels: Vec<(Id, Id)> = (channels.as_array().into_iter().flatten())
        .map(|channel| Ok((id(&channel["id"])?, id(&channel["category_id"])?)))
        .collect::<Result<_>>()?;
    let order = crate::reorder::merge(shown, &categories, &channels);
    let body: Vec<Value> = (order.iter())
        .map(|(category, list)| {
            let list: Vec<String> = list.iter().map(|channel| encode(channel)).collect();
            serde_json::json!({"id": encode(category), "channels": list})
        })
        .collect();
    let reply = client
        .request(Method::PUT, "/v1/channels/order")
        .json(&serde_json::json!({ "categories": body }))
        .send()
        .await?;
    match reply.status() {
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => return Ok(false),
        StatusCode::BAD_REQUEST => {
            // Older servers treat "order" as a channel ID and reject its encoding.
            let error = reply.json::<Value>().await?;
            if error["error"] == "invalid_encoding" {
                return Ok(false);
            }
            anyhow::bail!("channel order rejected");
        }
        _ => reply.error_for_status()?,
    };
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn rename_channel(
    client: &KeyClient<'_>,
    id: &Id,
    name: &str,
    topic: Option<&str>,
    audio_kbps: Option<u32>,
    member_limit: Option<u32>,
    slow_mode_secs: Option<u32>,
    nsfw: Option<bool>,
) -> Result<()> {
    // The update also replaces category and position. Read them just before saving.
    let catalog = client.catalog().await?;
    let channel = catalog
        .channels
        .iter()
        .find(|channel| &channel.id == id)
        .context("channel no longer visible")?;
    let current_topic = if topic.is_none() {
        channel
            .topic_ct
            .as_deref()
            .map(|ct| client.decrypt_metadata(Metadata::ChannelTopic, id, ct))
            .transpose()?
    } else {
        None
    };
    let topic = topic.map(str::as_bytes).or(current_topic.as_deref());
    let mut body = channel_update(channel, name, topic, |kind, text| {
        client.encrypt_metadata(kind, id, text)
    })?;
    if let Some(kbps) = audio_kbps {
        body["audio_kbps"] = kbps.into();
        body["audio_kbps_max"] = MAX_AUDIO_KBPS.into();
    }
    if let Some(limit) = member_limit {
        body["member_limit"] = limit.into();
    }
    if let Some(secs) = slow_mode_secs {
        body["slow_mode_secs"] = secs.into();
    }
    if let Some(nsfw) = nsfw {
        body["nsfw"] = nsfw.into();
    }
    client
        .request(Method::PUT, &format!("/v1/channels/{}", encode(id)))
        .json(&body)
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

fn channel_update(
    channel: &WireChannel,
    name: &str,
    topic: Option<&[u8]>,
    encrypt: impl Fn(Metadata, &[u8]) -> Result<String>,
) -> Result<Value> {
    Ok(json!({
        "category_id": channel.category_id.as_deref().context("channel has no category")?,
        "position": channel.position,
        "name_ct": encrypt(Metadata::ChannelName, name.as_bytes())?,
        "topic_ct": topic.map(|topic| encrypt(Metadata::ChannelTopic, topic)).transpose()?,
    }))
}

pub(super) async fn rename_category(client: &KeyClient<'_>, id: &Id, name: &str) -> Result<()> {
    let categories = managed_categories(client).await?;
    let category = categories
        .iter()
        .find(|category| &category.id == id)
        .context("category no longer exists")?;
    let body = category_update(category.position, name, |kind, text| {
        client.encrypt_metadata(kind, id, text)
    })?;
    client
        .request(Method::PUT, &format!("/v1/categories/{}", encode(id)))
        .json(&body)
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

fn category_update(
    position: i64,
    name: &str,
    encrypt: impl Fn(Metadata, &[u8]) -> Result<String>,
) -> Result<Value> {
    Ok(json!({
        "position": position,
        "name_ct": encrypt(Metadata::CategoryName, name.as_bytes())?,
    }))
}

async fn managed_categories(
    client: &KeyClient<'_>,
) -> Result<Vec<rusttalk_core::client::Category>> {
    Ok(client
        .request(Method::GET, "/v1/categories")
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

/// The server replies a directory is built from, kept so a notice can refetch only its part.
pub(super) struct Sources {
    /// With every category for channel managers, who see empty ones too.
    catalog: Catalog,
    members: Value,
    me: Value,
    roles: Value,
    space: Value,
    emoji: Value,
}

impl Sources {
    pub(super) fn discard_channels(&mut self, ids: &HashSet<Id>) {
        self.catalog
            .channels
            .retain(|channel| !ids.contains(&channel.id));
    }
}

/// Who this app shows as the owner and as holding `review_reports`, from the last member
/// list and roles: the only people a report may go to (see `KeyClient::report`). `None`
/// before any directory loaded.
pub(super) fn visible_reviewers(state: &State) -> Option<rusttalk_core::client::Visible> {
    state.raw.as_ref().map(visible_in)
}

fn visible_in(sources: &Sources) -> rusttalk_core::client::Visible {
    let mut visible = rusttalk_core::client::Visible::default();
    let reviewing: HashSet<&str> = (sources.roles["roles"].as_array().into_iter().flatten())
        .filter(|role| {
            (role["permissions"].as_array().into_iter().flatten())
                .any(|permission| permission == "review_reports")
        })
        .filter_map(|role| role["id"].as_str())
        .collect();
    for row in sources.members.as_array().into_iter().flatten() {
        let Some(person) = (row["person_id"].as_str()).and_then(|id| decode::<32>(id).ok()) else {
            continue;
        };
        let roles = row["role_ids"].as_array().into_iter().flatten();
        for role in roles.filter_map(Value::as_str) {
            // A server has one owner. A second (say, a hidden member given the role)
            // stops reports until it's sorted, rather than picking one.
            if role == "owner" {
                visible.several_owners |= visible.owner.is_some_and(|owner| owner != person);
                visible.owner.get_or_insert(person);
            }
            if reviewing.contains(role) {
                visible.reviewers.insert(person);
            }
        }
    }
    visible
}

/// Fetch and decrypt names, channels, members and permissions, and report member changes.
pub(super) async fn directory(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
) -> Result<()> {
    // The parts don't depend on each other, so they cost one round trip instead of seven.
    // The manager-only parts come along when the last load said this person may see them.
    let (manager, locker) = match (&state.raw, &state.last) {
        (Some(raw), _) => (
            manages_channels(&raw.me, &raw.roles),
            holds(&raw.me, &raw.roles, "lock_down"),
        ),
        (None, Some(dir)) => (dir.perms.manage_channels, dir.perms.lock_down),
        (None, None) => (false, false),
    };
    let shared = &*client;
    let (catalog, members, me, roles, space, emoji, calendar, (categories, locked)) = tokio::join!(
        shared.catalog(),
        get(shared, "/v1/members"),
        get(shared, "/v1/me"),
        get(shared, "/v1/roles"),
        get(shared, "/v1/space"),
        emoji_list(shared),
        super::calendar::load(shared),
        async {
            tokio::join!(
                async {
                    match manager {
                        true => Some(managed_categories(shared).await),
                        false => None,
                    }
                },
                async {
                    match locker {
                        true => Some(fetch_lockdown(shared).await),
                        false => None,
                    }
                },
            )
        },
    );
    let mut catalog = catalog?;
    discard_unreadable(ctx, url, state, &catalog);
    let (members, me, roles) = (members?, me?, roles?);
    let (space, emoji, calendar) = (space?, emoji?, calendar?);
    // Rights that changed since the last load are fetched now.
    if manages_channels(&me, &roles) {
        catalog.categories = match categories {
            Some(categories) => categories?,
            None => managed_categories(client).await?,
        };
    }
    let lockdown = match (holds(&me, &roles, "lock_down"), locked) {
        (false, _) => None,
        (true, Some(locked)) => locked?,
        (true, None) => fetch_lockdown(client).await?,
    };
    let sources = Sources {
        catalog,
        members,
        me,
        roles,
        space,
        emoji,
    };
    rebuild(ctx, url, client, state, sources, calendar, lockdown).await
}

/// Lockdown, when this person may change it; `None` from servers without it.
async fn lockdown(
    client: &KeyClient<'_>,
    me: &Value,
    roles: &Value,
) -> Result<Option<crate::server::Lockdown>> {
    if !holds(me, roles, "lock_down") {
        return Ok(None);
    }
    fetch_lockdown(client).await
}

/// Lockdown, for someone who may change it; `None` from servers without it.
async fn fetch_lockdown(client: &KeyClient<'_>) -> Result<Option<crate::server::Lockdown>> {
    let reply = client
        .request(Method::GET, "/v1/settings/lockdown")
        .send()
        .await?;
    if reply.status() == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    Ok(Some(reply.error_for_status()?.json().await?))
}

/// Refetch only what a `channel_changed` notice says changed, then rebuild the directory.
pub(super) async fn reload(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
    part: Part,
) -> Result<()> {
    let Some(mut sources) = state.raw.take() else {
        return directory(ctx, url, client, state).await;
    };
    if matches!(part, Part::Other) {
        // Kept should the full load fail, so reports still see the last members and roles.
        state.raw = Some(sources);
        return directory(ctx, url, client, state).await;
    }
    let mut calendar = state.last.as_ref().and_then(|dir| dir.calendar.clone());
    let mut lockdown_now = state.last.as_ref().and_then(|dir| dir.lockdown.clone());
    let fetched: Result<()> = async {
        match part {
            Part::Channels => {
                sources.catalog = client.catalog().await?;
                discard_unreadable(ctx, url, state, &sources.catalog);
                if manages_channels(&sources.me, &sources.roles) {
                    sources.catalog.categories = managed_categories(client).await?;
                }
            }
            Part::Space => sources.space = get(client, "/v1/space").await?,
            Part::Emoji => sources.emoji = emoji_list(client).await?,
            Part::Calendar => calendar = super::calendar::load(client).await?,
            Part::Lockdown => lockdown_now = lockdown(client, &sources.me, &sources.roles).await?,
            Part::Other => unreachable!("loaded in full above"),
        }
        Ok(())
    }
    .await;
    // A failed fetch keeps the last sources (see `rebuild`).
    if let Err(error) = fetched {
        state.raw = Some(sources);
        return Err(error);
    }
    rebuild(ctx, url, client, state, sources, calendar, lockdown_now).await
}

/// Apply one member's new profile from a `member_changed` notice, fetching at most their
/// picture.
pub(super) async fn profile(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
    person: &str,
    profile: &MemberProfile,
) -> Result<()> {
    let own = encode(ctx.identity.certificate.person_id()) == person;
    let Some(mut sources) = state.raw.take() else {
        return directory(ctx, url, client, state).await;
    };
    // A timeout put on or ended: `/v1/me` has its reason for the banner.
    let timeout_changed = own && sources.me["timeout_until"].as_i64() != profile.timeout_until;
    if !patch_profile(&mut sources, person, profile, own) {
        // Not listed yet: a member this directory doesn't know, so load it all, keeping
        // the last sources should that fail (see `rebuild`).
        state.raw = Some(sources);
        return directory(ctx, url, client, state).await;
    }
    if timeout_changed {
        match get(client, "/v1/me").await {
            Ok(me) => sources.me = me,
            Err(error) => {
                state.raw = Some(sources);
                return Err(error);
            }
        }
    }
    let calendar = state.last.as_ref().and_then(|dir| dir.calendar.clone());
    let lockdown = state.last.as_ref().and_then(|dir| dir.lockdown.clone());
    rebuild(ctx, url, client, state, sources, calendar, lockdown).await
}

/// Write a profile into the member's row (and the own `/v1/me` reply), as a fresh
/// `/v1/members` would list it. False when the member isn't listed.
fn patch_profile(sources: &mut Sources, person: &str, profile: &MemberProfile, own: bool) -> bool {
    let Some(row) = member_row(&mut sources.members, person) else {
        return false;
    };
    row["display_name_ct"] = json!(profile.display_name_ct);
    row["avatar_hash"] = json!(profile.avatar_hash);
    row["bio_ct"] = json!(profile.bio_ct);
    set_newer_field(row, "status_ct", &profile.status_ct);
    set_newer_field(row, "local_time_ct", &profile.local_time_ct);
    set_newer_field(row, "banner_ct", &profile.banner_ct);
    set_newer_field(row, "banner_picture_hash", &profile.banner_picture_hash);
    if let Some(guestbook) = profile.guestbook {
        row["guestbook"] = json!(guestbook);
    }
    row["hide_offline"] = json!(profile.hide_offline);
    row["avatar_initialized"] = json!(profile.avatar_initialized);
    row["voice_muted"] = json!(profile.voice_muted);
    match profile.timeout_until {
        Some(until) => row["timeout_until"] = json!(until),
        None => _ = row.as_object_mut().map(|row| row.remove("timeout_until")),
    }
    if own {
        sources.me["hide_offline"] = json!(profile.hide_offline);
    }
    true
}

/// Write a field that older servers don't store only where this server does: a null key
/// would tell the next rebuild that it does, and the app would publish forever (#776).
fn set_newer_field(row: &mut Value, key: &str, value: &Option<String>) {
    if value.is_some() || row.get(key).is_some() {
        row[key] = json!(value);
    }
}

fn member_row<'a>(members: &'a mut Value, person: &str) -> Option<&'a mut Value> {
    (members.as_array_mut()?.iter_mut()).find(|row| row["person_id"].as_str() == Some(person))
}

/// Keep the kept member list's presence current, so a rebuild without a fresh member
/// list doesn't show an old one.
pub(super) fn presence_changed(state: &mut State, person: &str, presence: Presence) {
    if let Some(row) = (state.raw.as_mut()).and_then(|s| member_row(&mut s.members, person)) {
        row["presence"] = json!(presence);
    }
}

/// Keep the kept own status current after setting it.
pub(super) fn status_changed(state: &mut State, status: Status) {
    if let Some(sources) = &mut state.raw {
        sources.me["status"] = json!(status);
    }
}

/// Forget channels and DMs the catalog no longer lists for us. A successful catalog is
/// authoritative, also when a later request of the same load fails.
fn discard_unreadable(ctx: &Ctx, url: &Url, state: &mut State, catalog: &Catalog) {
    if let Some(before) = &state.last {
        let readable: HashMap<_, _> = catalog.channels.iter().map(|c| (c.id, c)).collect();
        let channels = before
            .categories
            .iter()
            .flat_map(|c| &c.channels)
            .filter(|c| readable.get(&c.id).is_none_or(|new| new.kind == "dm"))
            .map(|c| c.id);
        let dms = before
            .dms
            .iter()
            .filter(|dm| {
                readable.get(&dm.channel).is_none_or(|new| {
                    new.kind != "dm"
                        || new.peer.as_deref().and_then(|p| decode(p).ok()) != Some(dm.peer)
                })
            })
            .map(|dm| dm.channel);
        state.discard_channels(ctx, url, channels.chain(dms).collect());
    }
}

/// Whether this member's roles grant `manage_channels`, as the directory's permissions read.
fn manages_channels(me: &Value, roles: &Value) -> bool {
    holds(me, roles, "manage_channels")
}

/// Whether one of this person's roles grants `permission`.
fn holds(me: &Value, roles: &Value, permission: &str) -> bool {
    let mine = me["role_ids"].as_array();
    (roles["roles"].as_array().into_iter().flatten()).any(|role| {
        mine.is_some_and(|mine| mine.contains(&role["id"]))
            && (role["permissions"].as_array())
                .is_some_and(|flags| flags.contains(&json!(permission)))
    })
}

/// Decrypt the sources into a directory, show it and report member changes.
async fn rebuild(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
    sources: Sources,
    calendar: Option<Calendar>,
    lockdown: Option<crate::server::Lockdown>,
) -> Result<()> {
    let Sources {
        catalog,
        members,
        me,
        roles,
        space,
        emoji,
    } = &sources;
    client.slow_mode = (catalog.channels.iter())
        .filter(|channel| channel.slow_mode_secs.is_some_and(|secs| secs > 0))
        .map(|channel| channel.id)
        .collect();
    let joined_kbps = state.voice.as_ref().and_then(|live| {
        let channel = catalog.channels.iter().find(|c| c.id == live.channel)?;
        channel.audio_kbps
    });
    // Shown with the pictures already decoded; the serve loop loads the rest when idle,
    // from the disk cache or the server.
    let built = (|| -> Result<_> {
        let (pictures, _, _) = known_pictures(
            client.space().id,
            members,
            space,
            emoji,
            &state.pictures,
            &no_banners(),
        )?;
        let (dir, waiting) = build(
            client,
            catalog,
            members,
            me,
            roles,
            space,
            emoji,
            &|id: &Id, hash: Option<&str>| pictures.get(&picture_key(id, hash?)).cloned(),
        )?;
        Ok((dir, pictures, waiting))
    })();
    // Whatever fails, the last sources stay: reports check their recipients against the
    // members and roles in them (see `visible_reviewers`).
    let (mut dir, pictures, waiting) = match built {
        Ok(built) => built,
        Err(error) => {
            state.raw = Some(sources);
            return Err(error);
        }
    };
    // A DM channel stays with the person it was first listed with. One the server
    // now lists with someone else is not shown, so nothing is sent there.
    dir.dms.retain(|dm| {
        let kept = client.bind_dm(dm.channel, dm.peer);
        if !kept && state.relabelled.insert(dm.channel) {
            tracing::warn!(
                lost = state.pins_lost,
                "not using a DM the server relabelled, or whose pin was lost"
            );
            let server = url.host_str().unwrap_or(t!("net.a_server"));
            ctx.send(Update::Failed(match state.pins_lost {
                true => t!("net.dm_pins_unreadable", server = server),
                false => t!("net.dm_skipped", server = server),
            }));
        }
        kept
    });
    dir.calendar = calendar;
    dir.lockdown = lockdown;
    super::save_pins(ctx, url, client, state);
    state.pictures = pictures;
    state.pictures_pending = true;
    if let Some(before) = &state.last
        && let Some(channel) = dir.notice_channel()
    {
        for (person, action, detail) in changes(before, &dir) {
            let name = member_name(&dir, &person);
            let name = if dir.members.iter().any(|m| m.person == person) {
                name
            } else {
                member_name(before, &person)
            };
            state.notices += 1;
            let mut id = state.server_id;
            id[..8].copy_from_slice(&state.notices.to_be_bytes());
            let msg = Msg {
                backfilled: false,
                id,
                person,
                at: now(),
                reply_to: None,
                quoted_author: None,
                edit_of: None,
                body: Body::Notice {
                    name,
                    action,
                    detail,
                },
                files: Vec::new(),
                live: None,
                sticker: None,
                replicas: Vec::new(),
                copy_files: Vec::new(),
            };
            ctx.send(Update::Notice(url.clone(), channel, msg));
        }
    }
    // Everyone in the call follows the channel's bitrate, also after a manager changes it.
    if let Some(kbps) = joined_kbps {
        super::voice::set_audio_kbps(state, kbps).await;
    }
    let joined = state.voice.as_ref().map(|live| live.channel);
    let deleted = joined.filter(|joined| {
        !dir.categories
            .iter()
            .flat_map(|category| &category.channels)
            .any(|channel| channel.id == *joined)
    });
    state.prune_history(&dir);
    super::recent::Listing::save(state, &dir, members, space);
    state.avatar_uninitialized =
        own_avatar_uninitialized(members, ctx.identity.certificate.person_id());
    super::reports::pin_first_owner(&ctx.data, &state.server_id, &visible_in(&sources));
    state.raw = Some(sources);
    state.last = Some(dir.clone());
    state.named = client.has_space_key();
    state.waiting_epochs = waiting;
    ctx.send(Update::Directory(url.clone(), Box::new(dir)));
    if let Some(channel) = deleted {
        leave_voice(ctx, url, client, state);
        ctx.send(Update::Call(url.clone(), channel, None));
    }
    super::cache_own_avatar(ctx, client, state);
    Ok(())
}

/// True only when the server explicitly advertises an uninitialized, empty own avatar.
/// Older servers omit `avatar_initialized`, so this returns false there.
pub(super) fn own_avatar_uninitialized(members: &Value, person: &Id) -> bool {
    let person = encode(person);
    members
        .as_array()
        .into_iter()
        .flatten()
        .find(|member| member["person_id"].as_str() == Some(person.as_str()))
        .is_some_and(|member| {
            member["avatar_initialized"] == false && member["avatar_hash"].is_null()
        })
}

/// The server's emoji and stickers, or none on servers from before them.
async fn emoji_list(client: &KeyClient<'_>) -> Result<Value> {
    let reply = client.request(Method::GET, "/v1/emoji").send().await?;
    if reply.status() == StatusCode::NOT_FOUND {
        return Ok(Value::Null);
    }
    Ok(reply.error_for_status()?.json().await?)
}

#[allow(clippy::too_many_arguments)]
fn build(
    client: &KeyClient<'_>,
    catalog: &Catalog,
    members: &Value,
    me: &Value,
    roles: &Value,
    space: &Value,
    emoji: &Value,
    picture: &impl Fn(&Id, Option<&str>) -> Option<Picture>,
) -> Result<(Directory, HashSet<i64>)> {
    let bytes = |kind: Metadata, id: &[u8], ct: Option<&str>| {
        let plain = client.decrypt_metadata(kind, id, ct?);
        if let Err(error) = &plain {
            tracing::warn!(error = %format_args!("{error:#}"), "name could not be decrypted");
        }
        plain.ok()
    };
    let text = |kind: Metadata, id: &[u8], ct: Option<&str>| {
        Some(String::from_utf8_lossy(&bytes(kind, id, ct)?).into_owned())
    };
    // Server, category and channel names sealed under a space key epoch this device
    // hasn't received yet: `Err(true)` until it arrives, so the app can say so instead of
    // using defaults. Every unheld epoch is kept, also one past a stale `latest`, to
    // reload once its key arrives (#834).
    let waiting = std::cell::RefCell::new(HashSet::new());
    let keys_pending = std::cell::Cell::new(false);
    let latest = client.latest_epoch(client.space());
    let held = |epoch| client.key(client.space(), epoch).is_some();
    let name = |kind: Metadata, id: &[u8], ct: Option<&str>| {
        sealed_name(text(kind, id, ct), kind, ct, latest, held).map_err(|unheld| match unheld {
            Some((epoch, on_its_way)) => {
                waiting.borrow_mut().insert(epoch);
                keys_pending.set(keys_pending.get() || on_its_way);
                on_its_way
            }
            None => false,
        })
    };
    let strings = |value: &Value| -> Vec<String> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect()
    };
    let my_roles = strings(&me["role_ids"]);
    let mut perms = Perms {
        owner: my_roles.iter().any(|role| role == "owner"),
        admin: my_roles
            .iter()
            .any(|role| role == "owner" || role == "admin"),
        rank: -1,
        ..Perms::default()
    };
    let mut role_list = Vec::new();
    for role in roles["roles"].as_array().into_iter().flatten() {
        let id = role["id"].as_str().context("role without ID")?.to_owned();
        let permissions = strings(&role["permissions"]);
        let rank = role["rank"].as_i64().unwrap_or_default();
        if my_roles.contains(&id) {
            perms.rank = perms.rank.max(rank);
            for permission in &permissions {
                match permission.as_str() {
                    "manage_channels" => perms.manage_channels = true,
                    "invite" => perms.invite = true,
                    "delete_messages" => perms.delete_messages = true,
                    "kick" => perms.kick = true,
                    "ban" => perms.ban = true,
                    "manage_roles" => perms.manage_roles = true,
                    "view_audit_log" => perms.audit = true,
                    "manage_server" => perms.manage_server = true,
                    "manage_emoji" => perms.manage_emoji = true,
                    "mute_members" => perms.mute_members = true,
                    "move_members" => perms.move_members = true,
                    "timeout_members" => perms.timeout_members = true,
                    "suggest_events" => perms.suggest_events = true,
                    "create_events" => perms.create_events = true,
                    "manage_events" => perms.manage_events = true,
                    "start_focus" => perms.start_focus = true,
                    "bypass_slow_mode" => perms.bypass_slow_mode = true,
                    "lock_down" => perms.lock_down = true,
                    "remove_recent_messages" => perms.remove_recent_messages = true,
                    "review_reports" => perms.review_reports = true,
                    "view_server_stats" => perms.stats = true,
                    _ => {}
                }
            }
        }
        let kind = role["kind"].as_str().unwrap_or_default();
        let builtin = match kind {
            "owner" => t!("role.owner"),
            "admin" => t!("role.admin"),
            "moderator" => t!("role.moderator"),
            "member" => t!("role.member"),
            _ => t!("role.new"),
        };
        let name = text(Metadata::RoleName, id.as_bytes(), role["name_ct"].as_str());
        let (color, separate) = bytes(
            Metadata::RoleDisplay,
            id.as_bytes(),
            role["display_ct"].as_str(),
        )
        .map_or((None, false), |display| parse_role_display(&display));
        role_list.push(Role {
            name_known: name.is_some() || (kind != "custom" && role["name_ct"].is_null()),
            name: name.unwrap_or_else(|| builtin.into()),
            id,
            rank,
            permissions,
            custom: kind == "custom",
            color,
            separate,
        });
    }
    // Highest rank first, as the server lists them.
    role_list.sort_by_key(|role| -role.rank);

    let mut categories: Vec<Category> = (catalog.categories.iter())
        .map(|category| Category {
            id: Some(category.id),
            name: name(
                Metadata::CategoryName,
                &category.id,
                Some(&category.name_ct),
            )
            .unwrap_or_else(|missing| match missing {
                true => t!("server.keys_pending").into(),
                false => t!("server.default_category").into(),
            }),
            channels: Vec::new(),
        })
        .collect();
    let mut loose = Vec::new();
    let mut dms = Vec::new();
    // Text before voice only where positions tie, as on servers nobody has reordered yet.
    let mut channels: Vec<_> = catalog.channels.iter().collect();
    channels.sort_by_key(|channel| (channel.position, channel.kind == "voice", channel.id));
    for channel in channels {
        if channel.kind == "dm" {
            if let Some(peer) = channel.peer.as_deref() {
                dms.push(Dm {
                    channel: channel.id,
                    peer: decode(peer)?,
                });
            }
            continue;
        }
        let entry = Channel {
            id: channel.id,
            name: name(
                Metadata::ChannelName,
                &channel.id,
                channel.name_ct.as_deref(),
            )
            .unwrap_or_else(|missing| match missing {
                true => t!("server.locked_channel").into(),
                false => t!("server.default_channel").into(),
            }),
            topic: text(
                Metadata::ChannelTopic,
                &channel.id,
                channel.topic_ct.as_deref(),
            )
            .unwrap_or_default(),
            voice: channel.kind == "voice",
            page: channel.kind == "page",
            forum: channel.kind == "forum",
            audio_kbps: channel.audio_kbps.unwrap_or(DEFAULT_AUDIO_KBPS),
            member_limit: channel.member_limit.unwrap_or(0),
            focus_until: channel.focus_until,
            slow_mode_secs: channel.slow_mode_secs.unwrap_or(0),
            nsfw: channel.nsfw,
            flags: (channel.flags.iter())
                .map(|entry| (entry.role_id.clone(), entry.flags))
                .collect(),
        };
        let category = categories.iter_mut().find(|category| {
            category
                .id
                .is_some_and(|id| channel.category_id.as_deref() == Some(encode(&id).as_str()))
        });
        match category {
            Some(category) => category.channels.push(entry),
            None => loose.push(entry),
        }
    }
    // Voice-only categories follow the rest only where positions tie.
    let position = |id: &Option<Id>| {
        (catalog.categories.iter())
            .find(|category| Some(category.id) == *id)
            .map_or(0, |category| category.position)
    };
    categories.sort_by_key(|c| {
        let voice = !c.channels.is_empty() && c.channels.iter().all(|ch| ch.voice);
        (position(&c.id), voice, c.id)
    });
    if !loose.is_empty() {
        categories.insert(
            0,
            Category {
                id: None,
                name: String::new(),
                channels: loose,
            },
        );
    }

    let mut list = Vec::new();
    let my_id = *client.identity.certificate.person_id();
    let mut my_name_hidden = false;
    for row in members.as_array().into_iter().flatten() {
        let person: Id = decode(row["person_id"].as_str().context("member without ID")?)?;
        let name = text(
            Metadata::DisplayName,
            &person,
            row["display_name_ct"].as_str(),
        );
        if person == my_id && name.is_none() && row["display_name_ct"].is_string() {
            my_name_hidden = true;
        }
        // My own name stays as typed, so I can see it and fix it in settings.
        let name = if person == my_id {
            name
        } else {
            crate::profile::received_name(name)
        };
        let devices = client
            .devices()
            .filter(|device| device.person_id() == &person)
            .map(|device| Device {
                signing_key: device.signing_key().to_bytes(),
                name: device.name().to_owned(),
                fingerprint: fingerprint(device.signing_key().as_bytes()),
            })
            .collect();
        list.push(Member {
            person,
            name,
            devices,
            roles: strings(&row["role_ids"]),
            avatar: picture(&person, row["avatar_hash"].as_str()),
            presence: serde_json::from_value(row["presence"].clone()).unwrap_or_default(),
            hide_offline: row["hide_offline"].as_bool().unwrap_or_default(),
            bio: received_bio(text(Metadata::Bio, &person, row["bio_ct"].as_str())),
            status: bytes(Metadata::Status, &person, row["status_ct"].as_str())
                .and_then(|clear| crate::profile::CustomStatus::received(&clear)),
            local_time: bytes(Metadata::LocalTime, &person, row["local_time_ct"].as_str())
                .and_then(|clear| crate::profile::received_offset(&clear)),
            banner: bytes(Metadata::Banner, &person, row["banner_ct"].as_str())
                .and_then(|clear| crate::banner::Banner::received(&clear)),
            banner_picture: match banner_hash(row) {
                None => BannerPicture::None,
                Some(hash) => (picture(&person, Some(&hash))).map_or_else(
                    || BannerPicture::Loading(picture_key(&person, &hash)),
                    BannerPicture::Shown,
                ),
            },
            guestbook: serde_json::from_value(row["guestbook"].clone()).ok(),
            voice_muted: row["voice_muted"].as_bool().unwrap_or_default(),
            timeout_until: row["timeout_until"].as_i64(),
        });
    }
    list.sort_by_cached_key(|member| {
        (
            member.name.is_none(),
            member.name.as_ref().map(|n| n.to_lowercase()),
        )
    });
    let mut emoji_items = Vec::new();
    for row in emoji["items"].as_array().into_iter().flatten() {
        let id: Id = decode(row["id"].as_str().context("emoji without ID")?)?;
        // Without a readable name it can't be typed or shown, so leave it out.
        let Some(name) = text(Metadata::EmojiName, &id, row["name_ct"].as_str()) else {
            continue;
        };
        emoji_items.push(CustomEmoji {
            id,
            name,
            sticker: row["kind"] == "sticker",
            pack: row["pack_id"]
                .as_str()
                .and_then(|pack| decode(pack).ok())
                .unwrap_or_default(),
            picture: picture(&id, row["image_hash"].as_str()),
        });
    }
    let mut packs = Vec::new();
    for row in emoji["packs"].as_array().into_iter().flatten() {
        let id: Id = decode(row["id"].as_str().context("pack without ID")?)?;
        // The Default pack has no name until someone renames it.
        packs.push(EmojiPack {
            id,
            name: text(Metadata::EmojiPackName, &id, row["name_ct"].as_str()),
        });
    }
    let limit = |key: &str| emoji[key].as_u64().unwrap_or_default() as usize;
    let server_id = client.space().id;
    let system_messages_supported = space.get("system_messages_ct").is_some();
    let system_messages = if space["system_messages_ct"].is_null() {
        SystemMessages::First
    } else {
        bytes(
            Metadata::SystemMessages,
            &server_id,
            space["system_messages_ct"].as_str(),
        )
        .and_then(|v| Id::try_from(v.as_slice()).ok())
        .map_or(SystemMessages::None, SystemMessages::Channel)
    };
    let first_text_channel = if system_messages_supported {
        space["first_text_channel"]
            .as_str()
            .map(decode)
            .transpose()?
    } else {
        categories
            .iter()
            .flat_map(|c| &c.channels)
            .find(|c| !c.page && !c.voice && !c.forum)
            .map(|c| c.id)
    };
    let server_name = name(Metadata::ServerName, &server_id, space["name_ct"].as_str());
    let directory = Directory {
        system_messages_supported,
        system_messages,
        first_text_channel,
        name: server_name.as_ref().ok().cloned(),
        server_name_pending: server_name == Err(true),
        keys_pending: keys_pending.get(),
        icon: picture(&server_id, space["icon_hash"].as_str()),
        status: serde_json::from_value(me["status"].clone()).ok(),
        hide_offline: me["hide_offline"].as_bool(),
        new_member_until: me["new_member_until"].as_i64(),
        timeout_reason: text(
            Metadata::TimeoutReason,
            &my_id,
            me["timeout_reason_ct"].as_str(),
        ),
        my_name_hidden,
        bios: (members.as_array().into_iter().flatten()).any(|row| row.get("bio_ct").is_some()),
        statuses: (members.as_array().into_iter().flatten())
            .any(|row| row.get("status_ct").is_some()),
        local_times: (members.as_array().into_iter().flatten())
            .any(|row| row.get("local_time_ct").is_some()),
        banners: (members.as_array().into_iter().flatten())
            .any(|row| row.get("banner_ct").is_some()),
        banner_pictures: (members.as_array().into_iter().flatten())
            .any(|row| row.get("banner_picture_hash").is_some()),
        me: *client.identity.certificate.person_id(),
        perms,
        categories,
        members: list.into(),
        dms,
        roles: role_list,
        default_role: roles["default_role_id"].as_str().unwrap_or_default().into(),
        emoji: emoji_items,
        emoji_max: (limit("max_emoji"), limit("max_stickers")),
        packs,
        packs_max: limit("max_packs"),
        calendar: None,
        lockdown: None,
    };
    Ok((directory, waiting.into_inner()))
}

/// A sealed name as decrypted, or why not: `Err(Some((epoch, on_its_way)))` while this
/// device lacks that space key epoch, `Err(None)` when it is unset or can't be read for
/// another reason. Only an epoch up to the newest the server lists is shown as on its way;
/// a later one may be broken, or `latest` may be stale, so it is still watched for.
fn sealed_name(
    plain: Option<String>,
    kind: Metadata,
    ct: Option<&str>,
    latest: Option<i64>,
    held: impl Fn(i64) -> bool,
) -> Result<String, Option<(i64, bool)>> {
    plain.ok_or_else(|| {
        let epoch = kind
            .epoch(&rusttalk_core::auth::decode_bytes(ct?).ok()?)
            .ok()?;
        (!held(epoch)).then(|| (epoch, latest.is_none_or(|latest| epoch <= latest)))
    })
}

/// A bio as decrypted, capped like the editor caps it, so nobody can send a huge card.
fn received_bio(bio: Option<String>) -> Option<String> {
    bio.map(|bio| crate::profile::fit_bio(&bio))
}

/// The cache key of a member's avatar or the server icon: its owner and ciphertext hash.
/// The owner is part of the key so one member cannot reuse another's picture.
pub(super) fn picture_key(owner: &Id, hash: &str) -> [u8; 32] {
    Sha256::new()
        .chain_update(owner)
        .chain_update(hash.as_bytes())
        .finalize()
        .into()
}

/// A member's banner picture hash as a [`picture_key`] hash, kept apart from their avatar
/// so a server can't make one show as the other.
fn banner_hash(row: &Value) -> Option<String> {
    (row["banner_picture_hash"].as_str()).map(|hash| format!("banner-picture/{hash}"))
}

/// Decoded pictures by [`picture_key`].
type Pictures = HashMap<[u8; 32], Picture>;

/// A picture a directory shows that isn't decoded yet.
struct Missing {
    kind: Metadata,
    id: Id,
    key: [u8; 32],
    path: String,
    field: &'static str,
    /// The hash the directory announced, which the fetched ciphertext must match.
    hash: String,
}

/// Whether `ct` is the ciphertext the directory announced, by the server's short hash.
/// Otherwise a server could serve an older picture under a newer hash, and it would stay
/// cached under that hash.
fn matches_hash(ct: &str, hash: &str) -> bool {
    rusttalk_core::auth::decode_bytes(ct)
        .is_ok_and(|bytes| encode(&Sha256::digest(&bytes)[..16]) == hash)
}

/// No banner pictures asked for, where only the decoded pictures and keys matter.
fn no_banners() -> HashSet<[u8; 32]> {
    HashSet::new()
}

/// The pictures these sources show: those already decoded in `last`, those to load, and
/// the keys of all of them, which the disk cache keeps. Banner pictures are only loaded
/// once a card, the Settings preview or the editor asks for them, by key, in `banners`
/// (#825): avatars, the icon and emoji load with the directory.
fn known_pictures(
    space_id: Id,
    members: &Value,
    space: &Value,
    emoji: &Value,
    last: &HashMap<[u8; 32], Picture>,
    banners: &HashSet<[u8; 32]>,
) -> Result<(Pictures, Vec<Missing>, HashSet<[u8; 32]>)> {
    let mut wanted = Vec::new();
    for row in members.as_array().into_iter().flatten() {
        if let (Some(id), Some(hash)) = (row["person_id"].as_str(), row["avatar_hash"].as_str()) {
            let path = format!("/v1/members/{id}/avatar");
            let hash = hash.to_owned();
            wanted.push((Metadata::Avatar, decode::<32>(id)?, hash, path, "avatar_ct"));
        }
        if let (Some(id), Some(hash)) = (row["person_id"].as_str(), banner_hash(row)) {
            let path = format!("/v1/members/{id}/banner-picture");
            wanted.push((
                Metadata::BannerPicture,
                decode::<32>(id)?,
                hash,
                path,
                "banner_picture_ct",
            ));
        }
    }
    if let Some(hash) = space["icon_hash"].as_str() {
        let path = "/v1/space/icon".to_owned();
        let hash = hash.to_owned();
        wanted.push((Metadata::ServerIcon, space_id, hash, path, "icon_ct"));
    }
    for row in emoji["items"].as_array().into_iter().flatten() {
        if let (Some(id), Some(hash)) = (row["id"].as_str(), row["image_hash"].as_str()) {
            let path = format!("/v1/emoji/{id}/image");
            wanted.push((
                Metadata::EmojiImage,
                decode::<32>(id)?,
                hash.to_owned(),
                path,
                "image_ct",
            ));
        }
    }
    let mut pictures = HashMap::new();
    let mut missing = Vec::new();
    let mut keys = HashSet::new();
    for (kind, id, hash, path, field) in wanted {
        let key = picture_key(&id, &hash);
        keys.insert(key);
        match last.get(&key) {
            Some(known) => {
                pictures.insert(key, known.clone());
            }
            None if matches!(kind, Metadata::BannerPicture) && !banners.contains(&key) => {}
            None => missing.push(Missing {
                kind,
                id,
                key,
                path,
                field,
                hash: (hash.strip_prefix("banner-picture/").unwrap_or(&hash)).to_owned(),
            }),
        }
    }
    Ok((pictures, missing, keys))
}

/// What the pictures step loaded beside the serve loop, for [`open_pictures`]: those
/// from the disk cache, and the sealed ones fetched.
pub(super) struct FoundPictures {
    cached: Pictures,
    fetched: Vec<(Missing, String)>,
}

/// Pictures decoded beside the serve loop, for [`finish_pictures`]; `new` came from the
/// server, the rest from the disk cache.
pub(super) struct Decoded {
    pictures: Pictures,
    new: HashSet<[u8; 32]>,
}

/// Start loading the pictures the last directory went without, as work for a task of its
/// own; [`open_pictures`] and [`finish_pictures`] then show them. Only tried once per
/// load: what fails waits for the next one. Also runs with none missing, so the disk
/// cache drops pictures the directory no longer lists.
pub(super) fn start_pictures(
    client: &KeyClient<'_>,
    state: &mut State,
) -> Result<Option<impl Future<Output = Result<FoundPictures>> + Send + 'static>> {
    state.pictures_pending = false;
    let Some(sources) = &state.raw else {
        return Ok(None);
    };
    let (_, missing, keys) = known_pictures(
        client.space().id,
        &sources.members,
        &sources.space,
        &sources.emoji,
        &state.pictures,
        &state.banners,
    )?;
    // A banner asked for that is no longer listed isn't loaded later either.
    state.banners.retain(|key| keys.contains(key));
    let store = state.cache.clone().expect("started server");
    let files = client.file_client();
    Ok(Some(find_pictures(files, missing, store)))
}

/// Load pictures from the encrypted disk cache, or else fetch them, at most
/// [`super::PARALLEL`] at a time so a slow one doesn't hold up the rest.
async fn find_pictures(
    files: FileClient,
    mut missing: Vec<Missing>,
    store: Arc<Store>,
) -> Result<FoundPictures> {
    // Disk reads and decoding block, so they run off the two network workers.
    let (cached, missing) = tokio::task::spawn_blocking(move || {
        let mut cached = HashMap::new();
        missing.retain(|m| {
            let found = (store.picture(&m.key)).and_then(|bytes| decoded(m.kind, &bytes));
            found.map(|found| cached.insert(m.key, found)).is_none()
        });
        (cached, missing)
    })
    .await?;
    let files = &files;
    let replies = super::bounded(
        (missing.into_iter())
            .map(|picture| async move {
                let reply = files.get_json::<Value>(&picture.path).await;
                (picture, reply)
            })
            .collect(),
    )
    .await;
    let mut fetched = Vec::new();
    for (picture, reply) in replies {
        match reply {
            Ok(reply) => match reply[picture.field].as_str() {
                Some(ct) if matches_hash(ct, &picture.hash) => {
                    fetched.push((picture, ct.to_owned()));
                }
                Some(_) => tracing::warn!(path = picture.path, "picture does not match its hash"),
                None => {}
            },
            Err(error) => {
                tracing::warn!(error = %format_args!("{error:#}"), "picture could not be fetched");
            }
        }
    }
    Ok(FoundPictures { cached, fetched })
}

/// Decrypt what [`start_pictures`] fetched, which needs the keys but is quick, and decode
/// it in a task of its own.
pub(super) fn open_pictures(
    client: &KeyClient<'_>,
    found: FoundPictures,
) -> impl Future<Output = Result<Decoded>> + Send + 'static {
    let FoundPictures { cached, fetched } = found;
    let opened: Vec<_> = (fetched.into_iter())
        .filter_map(|(missing, ct)| {
            match client.decrypt_metadata(missing.kind, &missing.id, &ct) {
                Ok(bytes) => Some((missing.kind, missing.key, bytes)),
                Err(error) => {
                    tracing::warn!(error = %format_args!("{error:#}"), "picture could not be decrypted");
                    None
                }
            }
        })
        .collect();
    async move {
        Ok(tokio::task::spawn_blocking(move || {
            let mut pictures = cached;
            let mut new = HashSet::new();
            for (kind, key, bytes) in opened {
                if let Some(picture) = decoded(kind, &bytes) {
                    pictures.insert(key, picture);
                    new.insert(key);
                }
            }
            Decoded { pictures, new }
        })
        .await?)
    }
}

/// Show the directory again with the pictures it still lists, and return the disk cache
/// update for a task of its own: the new pictures saved, and what isn't listed dropped.
/// A newer directory keeps what it lists too; its own pictures step loads only the rest.
pub(super) async fn finish_pictures(
    ctx: &Ctx,
    url: &Url,
    client: &mut KeyClient<'_>,
    state: &mut State,
    decoded: Decoded,
) -> Result<Option<impl Future<Output = Result<()>> + Send + 'static>> {
    let Some(sources) = &state.raw else {
        return Ok(None);
    };
    let (_, _, keys) = known_pictures(
        client.space().id,
        &sources.members,
        &sources.space,
        &sources.emoji,
        &state.pictures,
        &no_banners(),
    )?;
    let Decoded { mut pictures, new } = decoded;
    pictures.retain(|key, _| keys.contains(key));
    let new: Vec<_> = (pictures.iter())
        .filter(|(key, _)| new.contains(*key))
        .map(|(key, picture)| (*key, picture.bytes.clone()))
        .collect();
    let store = state.cache.clone().expect("started server");
    let save = async move {
        tokio::task::spawn_blocking(move || store.save_pictures(&new, &keys)).await?;
        Ok(())
    };
    if !pictures.is_empty() {
        state.pictures.extend(pictures);
        if let Some(sources) = state.raw.take() {
            let calendar = state.last.as_ref().and_then(|dir| dir.calendar.clone());
            let lockdown = state.last.as_ref().and_then(|dir| dir.lockdown.clone());
            // Showing them again isn't a new directory: a pictures step still due stays due.
            let pending = state.pictures_pending;
            rebuild(ctx, url, client, state, sources, calendar, lockdown).await?;
            state.pictures_pending = pending;
        }
    }
    Ok(Some(save))
}

/// A decoded frame as an image and how long it shows, in ms.
pub(crate) fn frame_image(frame: image::Frame) -> (ColorImage, u32) {
    let (numer, denom) = frame.delay().numer_denom_ms();
    // Browsers also slow down GIF frames shorter than 20 ms.
    let ms = (numer / denom.max(1)).max(20);
    let image = frame.into_buffer();
    let size = [image.width() as usize, image.height() as usize];
    (ColorImage::from_rgba_unmultiplied(size, image.as_raw()), ms)
}

/// Decode a picture the way its kind allows: banner pictures only as
/// [`decode_banner_picture`] takes them, the rest as [`picture`] does.
pub(super) fn decoded(kind: Metadata, bytes: &[u8]) -> Option<Picture> {
    if !matches!(kind, Metadata::BannerPicture) {
        return picture(bytes);
    }
    match decode_banner_first_frame(bytes) {
        Ok(frame) => {
            let key: [u8; 32] = Sha256::digest(bytes).into();
            let (first, bytes) = (frame_image(frame), Arc::new(bytes.to_vec()));
            // An animated one decodes the rest only when it plays (#822).
            Some(match image::guess_format(&bytes) {
                Ok(image::ImageFormat::Gif) => {
                    Picture::lazy_with(key, first, bytes, decode_banner_picture)
                }
                _ => Picture::new(key, vec![first], bytes),
            })
        }
        Err(error) => {
            tracing::warn!(error = %format_args!("{error:#}"), "banner picture could not be decoded");
            None
        }
    }
}

/// Decode a profile picture, server icon, emoji or sticker. Of a GIF only the first frame
/// is decoded here; the rest wait until it plays, as most never do.
pub(crate) fn picture(bytes: &[u8]) -> Option<Picture> {
    let key: [u8; 32] = Sha256::digest(bytes).into();
    let first = match decode_profile_first_frame(bytes) {
        Ok(first) => frame_image(first),
        Err(error) => {
            tracing::warn!(error = %format_args!("{error:#}"), "picture could not be decoded");
            return None;
        }
    };
    let bytes = Arc::new(bytes.to_vec());
    Some(match image::guess_format(&bytes) {
        Ok(image::ImageFormat::Gif) => Picture::lazy(key, first, bytes),
        _ => Picture::new(key, vec![first], bytes),
    })
}

/// Membership changes between two directory loads: (person, action, details).
fn changes(before: &Directory, after: &Directory) -> Vec<(Id, &'static str, String)> {
    let mut out = Vec::new();
    for member in &after.members {
        if !before.members.iter().any(|old| old.person == member.person) {
            let id = t!("home.detail_id", fingerprint = fingerprint(&member.person));
            out.push((member.person, "joined", id));
        }
    }
    for old in &before.members {
        if after
            .members
            .iter()
            .all(|member| member.person != old.person)
        {
            let id = t!("home.detail_id", fingerprint = fingerprint(&old.person));
            out.push((old.person, "left", id));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name is "waiting" only while it is sealed under an epoch this device lacks and
    /// the server lists; anything else gets the usual defaults (#834).
    #[test]
    fn names_wait_only_for_keys_on_their_way() {
        use rusttalk_core::keys::random_key;
        let kind = Metadata::ChannelName;
        let sealed = |epoch| {
            encode(
                &kind
                    .seal(
                        &[1; 32],
                        &[2; 32],
                        epoch,
                        &random_key().unwrap(),
                        b"general",
                    )
                    .unwrap(),
            )
        };
        let (one, three) = (sealed(1), sealed(3));
        let held = |epoch| epoch == 2;
        let read = |plain: Option<&str>, ct: Option<&str>| {
            sealed_name(plain.map(str::to_owned), kind, ct, Some(2), held)
        };
        assert_eq!(read(Some("general"), Some(&one)), Ok("general".into()));
        assert_eq!(read(None, None), Err(None), "no name set");
        assert_eq!(
            read(None, Some(&one)),
            Err(Some((1, true))),
            "an older epoch still on its way"
        );
        assert_eq!(
            read(None, Some("not base64!")),
            Err(None),
            "broken encoding"
        );
        assert_eq!(
            read(None, Some(&encode(&[0; 4]))),
            Err(None),
            "too short for an epoch"
        );
        let two = sealed(2);
        assert_eq!(
            read(None, Some(&two)),
            Err(None),
            "key held, so it failed to open"
        );
        // Renamed right after a rotation this device hasn't synced yet: not shown as on its
        // way, but still watched, so its key arriving reloads the name.
        assert_eq!(read(None, Some(&three)), Err(Some((3, false))));
        // Before the server lists any epoch, a missing key is still taken as on its way.
        let unknown = sealed_name(None, kind, Some(&three), None, held);
        assert_eq!(unknown, Err(Some((3, true))));
    }

    #[test]
    fn a_picture_must_match_the_hash_it_was_announced_with() {
        let ct = encode(&[7; 64]);
        let hash = encode(&Sha256::digest([7; 64])[..16]);
        assert!(matches_hash(&ct, &hash));
        // An older picture served under the newer hash is dropped, not cached.
        assert!(!matches_hash(&encode(&[8; 64]), &hash));
        assert!(!matches_hash("not base64!", &hash));
        // Banners are keyed apart from avatars, but checked against the server's hash.
        let row = json!({"person_id": encode(&[1; 32]), "banner_picture_hash": hash});
        let asked = HashSet::from([picture_key(&[1; 32], &format!("banner-picture/{hash}"))]);
        let (_, missing, _) = known_pictures(
            [0; 32],
            &json!([row]),
            &Value::Null,
            &Value::Null,
            &HashMap::new(),
            &asked,
        )
        .unwrap();
        assert_eq!(missing[0].hash, hash);
    }

    #[test]
    fn report_recipients_come_from_the_shown_roles_and_one_owner() {
        let row = |person: u8, roles: &[&str]| json!({"person_id": encode(&[person; 32]), "role_ids": roles, "hide_offline": true});
        let sources = |members: Value| Sources {
            catalog: Catalog {
                channels: Vec::new(),
                categories: Vec::new(),
            },
            members,
            me: Value::Null,
            roles: json!({"roles": [
                {"id": "owner", "permissions": ["review_reports"]},
                {"id": "moderator", "permissions": ["kick", "review_reports"]},
                {"id": "member", "permissions": []},
            ]}),
            space: Value::Null,
            emoji: Value::Null,
        };
        let shown = visible_in(&sources(json!([
            row(1, &["owner"]),
            row(2, &["moderator"]),
            row(3, &["member"]),
        ])));
        assert_eq!(shown.owner, Some([1; 32]));
        assert!(!shown.several_owners);
        assert!(shown.reviewers.contains(&[2; 32]) && !shown.reviewers.contains(&[3; 32]));
        // A second member listed as owner, wherever in the list, stops reports (H2).
        let doubled = visible_in(&sources(json!([
            row(1, &["owner"]),
            row(2, &["moderator"]),
            row(9, &["owner"]),
        ])));
        assert!(doubled.several_owners);
        let report = rusttalk_core::client::check_reviewers(true, &[[1; 32]], &doubled);
        assert!(report.is_err());
    }

    #[test]
    fn banner_pictures_load_apart_from_avatars_and_only_at_their_size() -> Result<()> {
        use rusttalk_core::client::BANNER_PICTURE_SIZE;
        let a = encode(&[1; 32]);
        // The server gives both the same hash: they still get keys of their own.
        let members =
            json!([{"person_id": a, "avatar_hash": "same", "banner_picture_hash": "same"}]);
        let banner = picture_key(&[1; 32], "banner-picture/same");
        let (_, missing, _) = known_pictures(
            [9; 32],
            &members,
            &json!({}),
            &json!({}),
            &HashMap::new(),
            &HashSet::from([banner]),
        )?;
        let missing: Vec<_> = (missing.iter())
            .map(|m| (m.key, m.path.clone(), m.field))
            .collect();
        assert_eq!(missing.len(), 2);
        assert_ne!(missing[0].0, missing[1].0);
        assert_eq!(missing[1].0, banner);
        assert_eq!(missing[1].1, format!("/v1/members/{a}/banner-picture"));
        assert_eq!(missing[1].2, "banner_picture_ct");
        // A banner picture decodes only at its one size; an avatar-sized one doesn't.
        let avatar = include_bytes!("../../assets/rusttalk.png");
        assert!(decoded(Metadata::BannerPicture, avatar).is_none());
        assert!(decoded(Metadata::Avatar, avatar).is_some());
        let [width, height] = BANNER_PICTURE_SIZE;
        let mut banner = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(width, height))
            .write_to(&mut banner, image::ImageFormat::Jpeg)?;
        assert!(decoded(Metadata::BannerPicture, banner.get_ref()).is_some());
        Ok(())
    }

    fn banner_gif(width: u32, height: u32, frames: u8) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut encoder = image::codecs::gif::GifEncoder::new(&mut bytes);
        encoder.encode_frames((0..frames).map(|index| {
            let color = image::Rgba([index.wrapping_mul(80), 20, 40, 255]);
            let image = image::RgbaImage::from_pixel(width, height, color);
            image::Frame::from_parts(image, 0, 0, image::Delay::from_numer_denom_ms(50, 1))
        }))?;
        drop(encoder);
        Ok(bytes)
    }

    #[test]
    fn animated_banner_pictures_play_with_their_own_limits() -> Result<()> {
        use rusttalk_core::client::BANNER_PICTURE_SIZE;
        // Wider than an avatar may be: the rest decodes only with the banner's checks.
        let [width, height] = BANNER_PICTURE_SIZE;
        let gif = banner_gif(width, height, 3)?;
        let picture = decoded(Metadata::BannerPicture, &gif).context("decodes")?;
        assert_eq!(picture.first.0.size, [width as usize, height as usize]);
        let mut rest = None;
        for _ in 0..500 {
            rest = picture.rest(|| {});
            if rest.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(rest.context("decoded in time")?.len(), 2);
        // Not 4:1, or too small: the drawn banner shows instead.
        assert!(decoded(Metadata::BannerPicture, &banner_gif(480, 121, 2)?).is_none());
        assert!(decoded(Metadata::BannerPicture, &banner_gif(160, 40, 2)?).is_none());
        Ok(())
    }

    #[test]
    fn only_new_pictures_are_left_to_fetch() -> Result<()> {
        let (a, b, emoji_id) = (encode(&[1; 32]), encode(&[2; 32]), encode(&[3; 32]));
        let members = json!([
            {"person_id": a, "avatar_hash": "known"},
            {"person_id": b, "avatar_hash": "new"},
            {"person_id": encode(&[4; 32]), "avatar_hash": null},
        ]);
        let space = json!({"icon_hash": "icon"});
        let emoji = json!({"items": [{"id": emoji_id, "image_hash": "smile"}]});
        let known = picture(include_bytes!("../../assets/rusttalk.png")).context("decodes")?;
        let last = HashMap::from([
            (picture_key(&[1; 32], "known"), known.clone()),
            // Not shown anymore, so dropped.
            (picture_key(&[2; 32], "old"), known),
        ]);
        let (pictures, missing, keys) =
            known_pictures([9; 32], &members, &space, &emoji, &last, &no_banners())?;
        assert_eq!(
            pictures.keys().collect::<Vec<_>>(),
            [&picture_key(&[1; 32], "known")]
        );
        let missing: Vec<_> = (missing.iter())
            .map(|m| (m.key, m.path.as_str(), m.field))
            .collect();
        assert_eq!(
            missing,
            [
                (
                    picture_key(&[2; 32], "new"),
                    format!("/v1/members/{b}/avatar").as_str(),
                    "avatar_ct"
                ),
                (picture_key(&[9; 32], "icon"), "/v1/space/icon", "icon_ct"),
                (
                    picture_key(&[3; 32], "smile"),
                    format!("/v1/emoji/{emoji_id}/image").as_str(),
                    "image_ct"
                ),
            ]
        );
        // The disk cache keeps every picture shown, decoded or not, and only those.
        let shown = [
            picture_key(&[1; 32], "known"),
            picture_key(&[2; 32], "new"),
            picture_key(&[9; 32], "icon"),
            picture_key(&[3; 32], "smile"),
        ];
        assert_eq!(keys, HashSet::from(shown));
        Ok(())
    }

    #[test]
    fn banner_pictures_load_only_once_something_asks_for_them() -> Result<()> {
        let (a, b) = (encode(&[1; 32]), encode(&[2; 32]));
        let members = json!([
            {"person_id": a, "banner_picture_hash": "one"},
            {"person_id": b, "banner_picture_hash": "two"},
        ]);
        let (one, two) = (
            picture_key(&[1; 32], "banner-picture/one"),
            picture_key(&[2; 32], "banner-picture/two"),
        );
        let none = HashMap::new();
        // A directory load fetches no banner pictures, but the disk cache keeps them.
        let (_, missing, keys) = known_pictures(
            [9; 32],
            &members,
            &json!({}),
            &json!({}),
            &none,
            &no_banners(),
        )?;
        assert!(missing.is_empty());
        assert_eq!(keys, HashSet::from([one, two]));
        // A card asks for one: only that one loads.
        let asked = HashSet::from([two]);
        let (_, missing, _) =
            known_pictures([9; 32], &members, &json!({}), &json!({}), &none, &asked)?;
        let missing: Vec<_> = missing.iter().map(|m| (m.key, m.path.clone())).collect();
        assert_eq!(missing, [(two, format!("/v1/members/{b}/banner-picture"))]);
        // Once decoded it stays without asking, and isn't fetched again.
        let [width, height] = rusttalk_core::client::BANNER_PICTURE_SIZE;
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(width, height))
            .write_to(&mut bytes, image::ImageFormat::Jpeg)?;
        let shown = decoded(Metadata::BannerPicture, bytes.get_ref()).context("decodes")?;
        let last = HashMap::from([(two, shown)]);
        let (pictures, missing, _) =
            known_pictures([9; 32], &members, &json!({}), &json!({}), &last, &asked)?;
        assert!(missing.is_empty());
        assert!(pictures.contains_key(&two));
        Ok(())
    }

    #[test]
    fn a_profile_notice_updates_only_that_member() {
        let row = |id: &str, name: &str| {
            json!({"person_id": id, "presence": "online", "display_name_ct": name,
                "avatar_hash": "h1", "avatar_initialized": true, "bio_ct": null, "status_ct": null, "local_time_ct": null, "banner_ct": null,
                "role_ids": ["member"], "hide_offline": false})
        };
        let mut sources = Sources {
            catalog: Catalog {
                channels: Vec::new(),
                categories: Vec::new(),
            },
            members: json!([row("a", "old"), row("b", "other")]),
            me: json!({"hide_offline": false, "role_ids": ["member"]}),
            roles: Value::Null,
            space: Value::Null,
            emoji: Value::Null,
        };
        let mut profile = MemberProfile {
            display_name_ct: Some("new".into()),
            avatar_hash: Some("h1".into()),
            bio_ct: Some("bio".into()),
            status_ct: None,
            local_time_ct: None,
            banner_ct: None,
            banner_picture_hash: None,
            guestbook: None,
            hide_offline: true,
            avatar_initialized: true,
            voice_muted: true,
            timeout_until: None,
        };
        assert!(patch_profile(&mut sources, "a", &profile, true));
        let mut expected = row("a", "new");
        expected["bio_ct"] = json!("bio");
        expected["hide_offline"] = json!(true);
        expected["voice_muted"] = json!(true);
        assert_eq!(sources.members[0], expected);
        assert_eq!(sources.members[1], row("b", "other"));
        assert_eq!(sources.me["hide_offline"], true);
        profile.avatar_hash = None;
        assert!(patch_profile(&mut sources, "a", &profile, false));
        assert!(sources.members[0]["avatar_hash"].is_null());
        // A changed guestbook goes in as the member list would show it (#786).
        let state = rusttalk_core::guestbook::State {
            mode: rusttalk_core::guestbook::Mode::Open,
            shown: 2,
            rev: 5,
        };
        profile.guestbook = Some(state);
        assert!(patch_profile(&mut sources, "a", &profile, false));
        let read = serde_json::from_value(sources.members[0]["guestbook"].clone());
        assert_eq!(read.ok(), Some(state));
        // Someone this directory doesn't list yet needs a full load.
        assert!(!patch_profile(&mut sources, "c", &profile, false));
    }

    #[test]
    fn a_profile_notice_from_an_older_server_adds_no_newer_fields() {
        let old = json!({"person_id": "a", "presence": "online", "display_name_ct": "a",
            "avatar_hash": null, "avatar_initialized": true, "bio_ct": null,
            "role_ids": ["member"], "hide_offline": false});
        let mut sources = Sources {
            catalog: Catalog {
                channels: Vec::new(),
                categories: Vec::new(),
            },
            members: json!([old]),
            me: json!({"hide_offline": false, "role_ids": ["member"]}),
            roles: Value::Null,
            space: Value::Null,
            emoji: Value::Null,
        };
        let mut profile = MemberProfile {
            display_name_ct: Some("a".into()),
            avatar_hash: None,
            bio_ct: None,
            status_ct: None,
            local_time_ct: None,
            banner_ct: None,
            banner_picture_hash: None,
            hide_offline: false,
            avatar_initialized: true,
            voice_muted: false,
            timeout_until: None,
            guestbook: None,
        };
        assert!(patch_profile(&mut sources, "a", &profile, false));
        assert!(sources.members[0].get("status_ct").is_none());
        assert!(sources.members[0].get("local_time_ct").is_none());
        assert!(sources.members[0].get("banner_ct").is_none());
        // A server that sends the field stores it, and clearing it keeps the key.
        profile.status_ct = Some("ct".into());
        assert!(patch_profile(&mut sources, "a", &profile, false));
        assert_eq!(sources.members[0]["status_ct"], "ct");
        profile.status_ct = None;
        assert!(patch_profile(&mut sources, "a", &profile, false));
        assert!(sources.members[0]["status_ct"].is_null());
    }

    #[test]
    fn only_a_role_with_the_flag_manages_channels() {
        let roles = json!({"roles": [
            {"id": "member", "permissions": ["invite"]},
            {"id": "mods", "permissions": ["manage_channels"]},
        ]});
        assert!(!manages_channels(&json!({"role_ids": ["member"]}), &roles));
        assert!(manages_channels(
            &json!({"role_ids": ["member", "mods"]}),
            &roles
        ));
        assert!(!manages_channels(&Value::Null, &roles));
    }

    #[test]
    fn a_denied_channel_leaves_what_the_next_rebuild_starts_from() {
        let channel = |id: u8| WireChannel {
            id: [id; 32],
            kind: "text".into(),
            category_id: None,
            position: 0,
            name_ct: None,
            topic_ct: None,
            peer: None,
            audio_kbps: None,
            member_limit: None,
            focus_until: None,
            slow_mode_secs: None,
            nsfw: false,
            flags: Vec::new(),
        };
        let mut sources = Sources {
            catalog: Catalog {
                channels: vec![channel(1), channel(2)],
                categories: Vec::new(),
            },
            members: Value::Null,
            me: Value::Null,
            roles: Value::Null,
            space: Value::Null,
            emoji: Value::Null,
        };
        // A picture that finishes later rebuilds from these: the denied one stays out.
        sources.discard_channels(&HashSet::from([[2; 32]]));
        let left: Vec<_> = sources.catalog.channels.iter().map(|c| c.id).collect();
        assert_eq!(left, [[1; 32]]);
    }

    #[test]
    fn channel_update_keeps_order_and_encrypts_name_and_topic() {
        use rusttalk_core::{auth::decode_bytes, keys::random_key};

        let server = [1; 32];
        let id = [2; 32];
        let key = random_key().unwrap();
        let category_id = encode(&[3; 32]);
        let channel = WireChannel {
            id,
            kind: "text".into(),
            category_id: Some(category_id.clone()),
            position: 7,
            name_ct: None,
            topic_ct: None,
            peer: None,
            audio_kbps: None,
            member_limit: None,
            focus_until: None,
            slow_mode_secs: None,
            nsfw: false,
            flags: Vec::new(),
        };
        let encrypt =
            |kind: Metadata, text: &[u8]| Ok(encode(&kind.seal(&server, &id, 4, &key, text)?));
        let body = channel_update(&channel, "Release notes", Some(b"What's new"), encrypt).unwrap();
        assert_eq!(body["category_id"], category_id);
        assert_eq!(body["position"], 7);
        for (field, kind, expected) in [
            (
                "name_ct",
                Metadata::ChannelName,
                b"Release notes".as_slice(),
            ),
            ("topic_ct", Metadata::ChannelTopic, b"What's new".as_slice()),
        ] {
            let bytes = decode_bytes(body[field].as_str().unwrap()).unwrap();
            assert_eq!(kind.epoch(&bytes).unwrap(), 4);
            assert_eq!(kind.open(&server, &id, &key, &bytes).unwrap(), expected);
        }
        assert!(
            channel_update(&channel, "Release notes", None, encrypt).unwrap()["topic_ct"].is_null()
        );
    }

    #[test]
    fn category_update_keeps_position_and_encrypts_name() {
        use rusttalk_core::{auth::decode_bytes, keys::random_key};

        let server = [1; 32];
        let id = [3; 32];
        let key = random_key().unwrap();
        let body = category_update(11, "Projects", |kind, text| {
            Ok(encode(&kind.seal(&server, &id, 4, &key, text)?))
        })
        .unwrap();
        assert_eq!(body["position"], 11);
        let bytes = decode_bytes(body["name_ct"].as_str().unwrap()).unwrap();
        assert_eq!(
            Metadata::CategoryName
                .open(&server, &id, &key, &bytes)
                .unwrap(),
            b"Projects",
        );
    }

    fn member(person: u8, devices: &[&str]) -> Member {
        Member {
            banner_picture: Default::default(),
            person: [person; 32],
            name: Some(format!("P{person}")),
            devices: devices
                .iter()
                .map(|fp| Device {
                    signing_key: [0; 32],
                    name: "Desktop".into(),
                    fingerprint: (*fp).into(),
                })
                .collect(),
            roles: Vec::new(),
            avatar: None,
            presence: Default::default(),
            hide_offline: false,
            bio: None,
            status: None,
            local_time: None,
            banner: None,
            guestbook: None,
            voice_muted: false,
            timeout_until: None,
        }
    }

    #[test]
    fn a_received_bio_is_capped_like_a_typed_one() {
        let hostile = format!("{}{}", "x\n".repeat(1000), "y".repeat(5000));
        let bio = super::received_bio(Some(hostile)).unwrap();
        assert_eq!(bio.lines().count(), crate::profile::BIO_LINES);
        assert!(bio.chars().count() <= crate::profile::BIO_CHARS);
        assert_eq!(super::received_bio(None), None);
    }

    #[test]
    fn reports_joins_and_leaves_but_skips_device_changes() {
        let dir = |members: Vec<Member>| Directory {
            members: members.into(),
            ..Directory::default()
        };
        let before = dir(vec![member(1, &["a"]), member(2, &[]), member(3, &["c"])]);
        let after = dir(vec![
            member(1, &["a", "b"]),
            member(2, &["d"]),
            member(4, &[]),
        ]);
        let lines: Vec<_> = changes(&before, &after)
            .into_iter()
            .map(|(person, action, _)| (person[0], action))
            .collect();
        assert_eq!(lines, [(4, "joined"), (3, "left")]);
    }

    #[test]
    fn own_avatar_uninitialized_matches_only_unset_new_server_rows() {
        let me = [1; 32];
        let other = [2; 32];
        let me_id = encode(&me);
        let other_id = encode(&other);

        // New server, never set or cleared: eligible for default-avatar repair.
        let unset = json!([
            { "person_id": me_id, "avatar_initialized": false, "avatar_hash": null }
        ]);
        assert!(own_avatar_uninitialized(&unset, &me));

        // Explicitly cleared on a new server: never re-upload.
        let cleared = json!([
            { "person_id": me_id, "avatar_initialized": true, "avatar_hash": null }
        ]);
        assert!(!own_avatar_uninitialized(&cleared, &me));

        // Already has a picture: never re-upload.
        let present = json!([
            { "person_id": me_id, "avatar_initialized": true, "avatar_hash": "hash" }
        ]);
        assert!(!own_avatar_uninitialized(&present, &me));

        // Older server omits avatar_initialized: never send conditional writes or poll.
        let legacy = json!([
            { "person_id": me_id, "avatar_hash": null }
        ]);
        assert!(!own_avatar_uninitialized(&legacy, &me));

        // Only this account's own row counts.
        let other_unset = json!([
            { "person_id": other_id, "avatar_initialized": false, "avatar_hash": null },
            { "person_id": me_id, "avatar_initialized": true, "avatar_hash": null }
        ]);
        assert!(!own_avatar_uninitialized(&other_unset, &me));
    }

    fn gif(frames: u8) -> Vec<u8> {
        use image::{Delay, Frame, Rgba, RgbaImage, codecs::gif::GifEncoder};
        let mut bytes = Vec::new();
        let mut encoder = GifEncoder::new(&mut bytes);
        (encoder.encode_frames((0..frames).map(|index| {
            let image = RgbaImage::from_pixel(4, 4, Rgba([index * 40, 30, 60, 255]));
            Frame::from_parts(image, 0, 0, Delay::from_numer_denom_ms(50, 1))
        })))
        .unwrap();
        drop(encoder);
        bytes
    }

    #[test]
    fn animated_picture_loads_one_frame_and_decodes_the_rest_on_play() {
        let loaded = picture(&gif(3)).unwrap();
        let one_frame = 4 * 4 * 4;
        assert_eq!(loaded.held_bytes(), one_frame);
        let (tx, rx) = std::sync::mpsc::channel();
        let again = tx.clone();
        assert!(loaded.rest(move || tx.send(()).unwrap()).is_none());
        rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        // Every clone shares the decode; the frames are handed over, not kept.
        let copy = loaded.clone();
        let rest = copy.rest(|| panic!("decoded again")).unwrap();
        assert_eq!(rest.len(), 2);
        assert_eq!(
            rest[1].0.pixels[0],
            eframe::egui::Color32::from_rgb(80, 30, 60)
        );
        assert_eq!(loaded.held_bytes(), one_frame);
        // Asked again (textures dropped), they are decoded again from the file.
        assert!(loaded.rest(move || again.send(()).unwrap()).is_none());
        rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        assert_eq!(loaded.rest(|| panic!("decoded again")).unwrap().len(), 2);
    }

    #[test]
    fn many_animated_pictures_share_a_few_decoding_threads() {
        let file = gif(3);
        let pictures: Vec<_> = (0..300).map(|_| picture(&file).unwrap()).collect();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut threads = std::collections::HashSet::new();
        let mut waiting: Vec<_> = pictures.iter().collect();
        // A full queue leaves a picture for a later repaint; every decode that ends is one.
        loop {
            waiting.retain(|shown| {
                let tx = tx.clone();
                let done = move || tx.send(std::thread::current().id()).unwrap();
                match shown.rest(done) {
                    Some(rest) => {
                        assert_eq!(rest.len(), 2);
                        false
                    }
                    None => true,
                }
            });
            if waiting.is_empty() {
                break;
            }
            threads.insert(rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap());
        }
        threads.extend(rx.try_iter());
        assert!(
            threads.len() <= crate::server::PICTURE_WORKERS,
            "{threads:?}"
        );
    }

    #[test]
    fn still_picture_has_no_frames_to_decode() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(4, 4, image::Rgba([1, 2, 3, 255]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let still = picture(png.get_ref()).unwrap();
        assert_eq!(still.first.0.size, [4, 4]);
        assert!(
            still
                .rest(|| panic!("nothing to decode"))
                .unwrap()
                .is_empty()
        );
        assert_eq!(still.held_bytes(), 4 * 4 * 4);
    }
}
