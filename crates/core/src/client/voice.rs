//! Pinned, end-to-end encrypted voice sessions and caller-owned audio I/O.

mod control;
mod control_offer;
pub mod diagram;
mod live_file;
pub mod phone;
pub mod ring;
mod screen;
mod stats;
mod stream_audio;
pub mod terminal;
mod track_name;
mod watch;

use std::{
    collections::HashMap,
    sync::{Arc, atomic::Ordering::Relaxed},
};

use anyhow::{Context, Result, ensure};
use hkdf::Hkdf;
use livekit::{
    Room, RoomDataStreamOptions, RoomOptions,
    e2ee::{
        E2eeOptions, EncryptionType,
        key_provider::{KeyProvider, KeyProviderOptions},
    },
    options::{AudioEncoding, TrackPublishOptions},
    participant::ParticipantState,
    prelude::{LocalTrack, RemoteTrack},
    rtc_engine::SimulateScenario,
    webrtc::audio_source::RtcAudioSource,
};
use reqwest::Method;
use serde::Deserialize;
use sha2::Sha256;
use tokio::sync::mpsc;
use zeroize::Zeroizing;

pub use livekit::{
    ConnectionState, DisconnectReason, RoomEvent,
    prelude::{
        LocalTrackPublication, ParticipantIdentity, RemoteAudioTrack, RemoteParticipant, TrackSid,
        TrackSource,
    },
    webrtc::{audio_source::native::NativeAudioSource, audio_stream::native::NativeAudioStream},
};

use crate::{
    auth::{KnownServer, decode, encode},
    keys::{Key, Kind, Scope},
    pinned_tls,
};

use super::KeyClient;
pub use control_offer::ControlOffer;
pub use live_file::{DataLiveFiles, Hold, LiveDownload, LiveFileEvent};
pub use screen::{NativeVideoSource, NativeVideoStream, RemoteVideo, RemoteVideoTrack};
pub use stats::{CallTraffic, TrackStats, Traffic, VideoDetail, VideoFormat, VoiceStats};

/// Derive a 32-byte media key for one server, channel and channel-key epoch.
pub fn media_key(channel_key: &Key, server: &[u8; 32], channel: &[u8; 32], epoch: i64) -> Key {
    let mut key = Zeroizing::new([0; 32]);
    Hkdf::<Sha256>::new(None, channel_key.as_ref())
        .expand_multi_info(
            &[b"rusttalk-media-v1", server, channel, &epoch.to_be_bytes()],
            key.as_mut(),
        )
        .expect("32-byte HKDF-SHA256 output");
    key
}

/// LiveKit frame key slot for an epoch.
pub fn key_index(epoch: i64) -> i32 {
    epoch.rem_euclid(16) as i32
}

/// State to display while joining and for each participant in a joined room.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VoiceState {
    Connecting,
    Connected,
    Reconnecting,
    Disconnected,
}

const DEAFENED: &str = "deafened";

/// Untrusted participant status for display in the joined room.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct VoiceStatus {
    pub muted: bool,
    pub deafened: bool,
}

impl VoiceStatus {
    pub fn from_participant(participant: &RemoteParticipant) -> Self {
        Self::from_signals(
            participant
                .track_publications()
                .into_values()
                .map(|track| (track.source(), track.is_muted())),
            participant.attributes().get(DEAFENED).map(String::as_str),
        )
    }

    fn from_signals(
        tracks: impl IntoIterator<Item = (TrackSource, bool)>,
        deafened: Option<&str>,
    ) -> Self {
        let mut microphones = tracks
            .into_iter()
            .filter(|&(source, _)| source == TrackSource::Microphone);
        Self {
            muted: microphones
                .next()
                .is_some_and(|(_, muted)| muted && microphones.all(|(_, muted)| muted)),
            deafened: deafened == Some("1"),
        }
    }
}

/// People in a voice room, plus devices the server could not match to a current reader.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VoiceRoster {
    pub people: Vec<[u8; 32]>,
    /// Show these as "unknown device".
    pub unknown: usize,
}

impl VoiceRoster {
    /// The roster a `VoiceChanged` notice carries, or `None` from servers that send none,
    /// in which case ask `voice_participants`.
    pub fn from_notice(people: Option<&[String]>, unknown: Option<usize>) -> Result<Option<Self>> {
        people
            .zip(unknown)
            .map(|(people, unknown)| Self::decode(people, unknown))
            .transpose()
    }

    fn decode(people: &[String], unknown: usize) -> Result<Self> {
        Ok(Self {
            people: people
                .iter()
                .map(|id| decode(id))
                .collect::<Result<_, _>>()?,
            unknown,
        })
    }
}

#[derive(Deserialize)]
struct Roster {
    people: Vec<String>,
    unknown: usize,
}

#[derive(Deserialize)]
struct Token {
    token: String,
    /// Missing on servers from before channel bitrates.
    audio_kbps: Option<u32>,
}

/// The bitrate for channels and servers that set none.
pub const DEFAULT_AUDIO_KBPS: u32 = 64;
/// The highest channel bitrate this app offers, sent with a change so the server knows.
pub const MAX_AUDIO_KBPS: u32 = 320;
/// Above this a channel is for music: discontinuous transmission would cut quiet passages.
const MUSIC_AUDIO_KBPS: u32 = 128;

/// The server refused a join because the voice channel reached its member limit.
#[derive(Debug, thiserror::Error)]
#[error("voice channel is full")]
pub struct ChannelFull;

/// The server refused a join because a moderator put this person in a timeout.
#[derive(Debug, thiserror::Error)]
#[error("in a timeout")]
pub struct TimedOut;

#[derive(Deserialize)]
struct Problem {
    error: String,
}

fn scope(id: &[u8; 32]) -> Scope {
    Scope {
        kind: Kind::Channel,
        id: *id,
    }
}

fn signaling_url(server: &KnownServer) -> Result<reqwest::Url> {
    let mut url = server.address.clone();
    url.set_scheme("wss")
        .map_err(|_| anyhow::anyhow!("invalid LiveKit signaling origin"))?;
    pinned_tls::register(&url, server.tls_fingerprint).map_err(anyhow::Error::from_boxed)?;
    Ok(url)
}

/// A voice token and keys, ready to connect without borrowing the `KeyClient`, so the
/// caller can connect off its event loop and drop the join if it is cancelled.
pub struct PendingVoice {
    url: reqwest::Url,
    token: String,
    server: KnownServer,
    channel: [u8; 32],
    audio_kbps: u32,
    epoch: i64,
    key: Key,
    revocations: super::revocations::Revocations,
    name_keys: HashMap<i64, Key>,
    screen_names: HashMap<i64, Key>,
    stream_names: HashMap<i64, Key>,
    control_keys: HashMap<i64, Key>,
    terminal_keys: HashMap<i64, Key>,
    terminal_share_keys: HashMap<i64, Key>,
    diagram_keys: HashMap<i64, Key>,
    diagram_share_keys: HashMap<i64, Key>,
    ring_keys: HashMap<i64, Key>,
    watch_keys: HashMap<i64, Key>,
    held_keys: Vec<(i64, [u8; 32])>,
}

impl PendingVoice {
    /// Connect to LiveKit and build the encrypted `VoiceRoom`.
    pub async fn connect(self) -> Result<VoiceRoom> {
        let provider = KeyProvider::with_shared_key(
            KeyProviderOptions {
                ratchet_window_size: 0,
                ..Default::default()
            },
            self.key.to_vec(),
        );
        install_key(&provider, &self.key, self.epoch)?;
        let mut options = RoomOptions::default();
        options.encryption = Some(E2eeOptions {
            key_provider: provider.clone(),
            encryption_type: EncryptionType::Gcm,
        });
        options.join_retries = 0;
        options.auto_subscribe = false;
        options.data_stream =
            RoomDataStreamOptions::default().with_max_payload_byte_length(live_file::RECEIVE_CAP);
        let (room, events) = Room::connect(self.url.as_str(), &self.token, options)
            .await
            .context("connect to pinned LiveKit room")?;
        let changes = self.revocations.changes();
        let blocked = self.revocations.voice_identities(&self.server.server_id)?;
        let room = Arc::new(room);
        let grants = Arc::new(stream_audio::Reconciler::new(stream_audio::RoomGrants {
            room: room.clone(),
            keys: std::sync::Mutex::new(stream_audio::GrantKeys {
                stream_names: self.stream_names.clone(),
                watch_keys: self.watch_keys.clone(),
            }),
            sound: Default::default(),
        }));
        let grants_task = tokio::spawn(grants.clone().run(room.subscribe()));
        let voice = VoiceRoom {
            closing: None,
            changes,
            revocations: self.revocations,
            blocked,
            listening: HashMap::new(),
            room,
            events,
            server: self.server,
            channel: self.channel,
            audio_kbps: self.audio_kbps,
            epoch: self.epoch,
            provider,
            name_keys: self.name_keys,
            screen_names: self.screen_names,
            stream_names: self.stream_names,
            control_keys: self.control_keys,
            terminal_keys: self.terminal_keys,
            terminal_share_keys: self.terminal_share_keys,
            diagram_keys: self.diagram_keys,
            diagram_share_keys: self.diagram_share_keys,
            ring_keys: self.ring_keys,
            watch_keys: self.watch_keys,
            held_keys: self.held_keys,
            phone_consent: Default::default(),
            stats: stats::Sampler::default(),
            files: live_file::LiveFiles::default(),
            grants,
            _grants_task: stream_audio::AbortOnDrop(grants_task),
        };
        voice.reconcile_audio();
        Ok(voice)
    }
}

impl KeyClient<'_> {
    /// Ensure a fresh channel key, request a scoped token, and package everything needed to connect.
    pub async fn prepare_voice(&mut self, channel: &[u8; 32]) -> Result<PendingVoice> {
        crate::route::allow_realtime_media("Voice calls")?;
        self.sync_unless_fresh(scope(channel)).await?;
        let (epoch, key) = self.current_key(scope(channel))?;
        let key = key.clone();
        let response = self
            .request(
                Method::POST,
                &format!("/v1/voice/{}/token", encode(channel)),
            )
            .send()
            .await?;
        // Other refusals stay a reqwest error, so call recovery still sees their status.
        if let Some(error) = response.error_for_status_ref().err() {
            let code = match response.status() == reqwest::StatusCode::FORBIDDEN {
                true => {
                    (response.json::<Problem>().await).map_or_else(|_| String::new(), |p| p.error)
                }
                false => String::new(),
            };
            return Err(match code.as_str() {
                "voice_channel_full" => ChannelFull.into(),
                "timed_out" => TimedOut.into(),
                _ => error.into(),
            });
        }
        let reply: Token = response.json().await?;

        let server = self.server.known_server();
        let url = signaling_url(server)?;
        let key = media_key(&key, &server.server_id, channel, epoch);
        Ok(PendingVoice {
            url,
            token: reply.token,
            server: server.clone(),
            channel: *channel,
            audio_kbps: reply.audio_kbps.unwrap_or(DEFAULT_AUDIO_KBPS),
            epoch,
            key,
            revocations: self.revocations.clone(),
            name_keys: self.name_keys(channel, track_name::APP_AUDIO),
            screen_names: self.name_keys(channel, track_name::SCREEN),
            stream_names: self.name_keys(channel, track_name::STREAM_AUDIO),
            control_keys: self.name_keys(channel, control::LABEL),
            terminal_keys: self.name_keys(channel, terminal::LABEL),
            terminal_share_keys: self.name_keys(channel, terminal::SHARE_LABEL),
            diagram_keys: self.name_keys(channel, diagram::LABEL),
            diagram_share_keys: self.name_keys(channel, diagram::SHARE_LABEL),
            ring_keys: self.name_keys(channel, ring::LABEL),
            watch_keys: self.name_keys(channel, watch::LABEL),
            held_keys: self.held_keys(channel),
        })
    }

    /// Reconcile keys if needed, request a scoped token, and connect with the current epoch.
    pub async fn join_voice(&mut self, channel: &[u8; 32]) -> Result<VoiceRoom> {
        self.prepare_voice(channel).await?.connect().await
    }

    // Which channel keys `name_keys` derives from, so a call can tell when they changed.
    // Each key's commitment stands in for it, so no copy of a secret key is kept.
    pub(super) fn held_keys(&self, channel: &[u8; 32]) -> Vec<(i64, [u8; 32])> {
        let mut held: Vec<_> = self.held_commitments(scope(channel)).collect();
        held.sort_unstable_by_key(|(epoch, _)| *epoch);
        held
    }

    // Name keys for every held epoch, so app names published before a rotation still decrypt.
    fn name_keys(&self, channel: &[u8; 32], label: &[u8]) -> HashMap<i64, Key> {
        let server = &self.server.known_server().server_id;
        self.epoch_keys(scope(channel))
            .map(|(epoch, key)| {
                let media = media_key(key, server, channel, epoch);
                (epoch, track_name::derive(&media, label))
            })
            .collect()
    }

    /// Fetch who is currently in a voice channel.
    pub async fn voice_participants(&self, channel: &[u8; 32]) -> Result<VoiceRoster> {
        roster(self.request(Method::GET, &participants_path(channel))).await
    }
}

impl super::FileClient {
    /// `KeyClient::voice_participants`, for a task of its own.
    pub async fn voice_participants(&self, channel: &[u8; 32]) -> Result<VoiceRoster> {
        roster(self.request(Method::GET, &participants_path(channel))).await
    }
}

fn participants_path(channel: &[u8; 32]) -> String {
    format!("/v1/voice/{}/participants", encode(channel))
}

async fn roster(request: reqwest::RequestBuilder) -> Result<VoiceRoster> {
    let roster: Roster = request.send().await?.error_for_status()?.json().await?;
    VoiceRoster::decode(&roster.people, roster.unknown)
}

// Every slot holds the current key. Frames stamped with a retired epoch's slot then fail
// decryption, so a removed sender cannot be heard, and new SDK senders (index zero) start
// on the current key. The primary slot is written last because the provider tracks it.
fn install_key(provider: &KeyProvider, key: &Key, epoch: i64) -> Result<()> {
    let index = key_index(epoch);
    for slot in (0..16).filter(|slot| *slot != index).chain([index]) {
        ensure!(
            provider.set_shared_key(key.to_vec(), slot),
            "LiveKit rejected media key slot {slot}"
        );
    }
    Ok(())
}

/// A joined voice channel. Use the API events to reconcile keys alongside room events.
pub struct VoiceRoom {
    // Keep cleanup alive if a caller times out; a retry must await the same worker.
    closing: Option<tokio::task::JoinHandle<Result<(), livekit::RoomError>>>,
    revocations: super::revocations::Revocations,
    changes: tokio::sync::watch::Receiver<()>,
    blocked: std::collections::HashSet<String>,
    listening: HashMap<TrackSid, (ParticipantIdentity, String)>,
    room: Arc<Room>,
    events: mpsc::UnboundedReceiver<RoomEvent>,
    server: KnownServer,
    channel: [u8; 32],
    /// Opus bitrate for microphone and app audio published from here.
    audio_kbps: u32,
    epoch: i64,
    provider: KeyProvider,
    name_keys: HashMap<i64, Key>,
    screen_names: HashMap<i64, Key>,
    stream_names: HashMap<i64, Key>,
    /// Seal remote control messages; only the current epoch's is used.
    control_keys: HashMap<i64, Key>,
    /// Seal terminal messages (current epoch only) and open shares (any held epoch).
    terminal_keys: HashMap<i64, Key>,
    terminal_share_keys: HashMap<i64, Key>,
    /// Seal diagram messages (current epoch only) and open sessions (any held epoch).
    diagram_keys: HashMap<i64, Key>,
    diagram_share_keys: HashMap<i64, Key>,
    /// Seal the ring for a voice request; only the current epoch's is used.
    ring_keys: HashMap<i64, Key>,
    watch_keys: HashMap<i64, Key>,
    /// The channel keys the maps above were derived from; see `sync_key`.
    held_keys: Vec<(i64, [u8; 32])>,
    phone_consent: phone::Consent,
    stats: stats::Sampler,
    files: live_file::LiveFiles,
    /// Keeps who may receive our tracks up to date; see `stream_audio`.
    grants: Arc<stream_audio::Reconciler<stream_audio::RoomGrants>>,
    _grants_task: stream_audio::AbortOnDrop,
}

fn allows_source(
    permission: Option<&livekit_protocol::ParticipantPermission>,
    source: livekit_protocol::TrackSource,
) -> bool {
    permission.is_some_and(|p| {
        p.can_publish
            && (p.can_publish_sources.is_empty()
                || p.can_publish_sources.contains(&(source as i32)))
    })
}

impl VoiceRoom {
    /// Current installed channel-key epoch.
    pub fn epoch(&self) -> i64 {
        self.epoch
    }

    /// Local device identity used by LiveKit (see `auth::voice_identity`).
    pub fn identity(&self) -> ParticipantIdentity {
        self.room.local_participant().identity()
    }

    /// Whether this device's LiveKit grant allows microphone publication.
    pub fn can_publish(&self) -> bool {
        self.can_publish_source(livekit_protocol::TrackSource::Microphone)
    }

    fn can_publish_source(&self, source: livekit_protocol::TrackSource) -> bool {
        allows_source(self.room.local_participant().permission().as_ref(), source)
    }

    /// Install a newer verified channel key after KeyClient reconciles an API event.
    pub fn sync_key(&mut self, keys: &KeyClient<'_>) -> Result<bool> {
        ensure!(
            &self.server == keys.server.known_server(),
            "key client belongs to a different server"
        );
        let (epoch, key) = keys.current_key(scope(&self.channel))?;
        // This runs after every API event; most leave the channel's keys as they were.
        let held = keys.held_keys(&self.channel);
        if held != self.held_keys {
            self.rebuild_name_keys(keys);
            self.held_keys = held;
        }
        if epoch <= self.epoch {
            return Ok(false);
        }
        let key = media_key(key, &self.server.server_id, &self.channel, epoch);
        install_key(&self.provider, &key, epoch)?;
        self.epoch = epoch;
        self.switch_senders();
        Ok(true)
    }

    fn rebuild_name_keys(&mut self, keys: &KeyClient<'_>) {
        self.name_keys = keys.name_keys(&self.channel, track_name::APP_AUDIO);
        self.screen_names = keys.name_keys(&self.channel, track_name::SCREEN);
        self.stream_names = keys.name_keys(&self.channel, track_name::STREAM_AUDIO);
        self.control_keys = keys.name_keys(&self.channel, control::LABEL);
        self.terminal_keys = keys.name_keys(&self.channel, terminal::LABEL);
        self.terminal_share_keys = keys.name_keys(&self.channel, terminal::SHARE_LABEL);
        self.diagram_keys = keys.name_keys(&self.channel, diagram::LABEL);
        self.diagram_share_keys = keys.name_keys(&self.channel, diagram::SHARE_LABEL);
        self.ring_keys = keys.name_keys(&self.channel, ring::LABEL);
        self.watch_keys = keys.name_keys(&self.channel, watch::LABEL);
        // Tracks published under the new epoch's names could not be told apart before,
        // and a viewer's watch announcement may only open now.
        self.reconcile_audio();
        *self.grants.grants.keys.lock().expect("grant keys") = stream_audio::GrantKeys {
            stream_names: self.stream_names.clone(),
            watch_keys: self.watch_keys.clone(),
        };
        self.grants.wake();
    }

    fn switch_senders(&self) {
        let local = self.identity();
        for ((identity, _), cryptor) in self.room.e2ee_manager().frame_cryptors() {
            if identity == local {
                cryptor.set_key_index(key_index(self.epoch));
            }
        }
    }

    /// Next SDK event. Encrypted subscribed audio tracks arrive as `TrackSubscribed`.
    pub async fn next_event(&mut self) -> Option<RoomEvent> {
        loop {
            let event = tokio::select! {
                biased;
                _ = self.changes.changed() => {
                    match self.revocations.voice_identities(&self.server.server_id) {
                        Ok(blocked) => self.blocked = blocked,
                        Err(error) => {
                            tracing::warn!(%error, "cannot load revoked voice devices; closing room");
                            return None;
                        }
                    }
                    self.reconcile_audio();
                    continue;
                }
                event = self.events.recv() => event?,
            };
            #[allow(deprecated, reason = "discard the SDK's legacy raw stream events")]
            match &event {
                RoomEvent::TokenRefreshed { .. } => continue,
                RoomEvent::ByteStreamOpened {
                    reader,
                    participant_identity,
                    ..
                } => {
                    if let Some(reader) = reader.take() {
                        self.files.receive(participant_identity, reader);
                    }
                    continue;
                }
                RoomEvent::Disconnected { .. } => self.files.disconnect(),
                // Sealed remote control, terminal and diagram messages and rings; open
                // them with `open_control`, `open_terminal`, `open_diagram` and `open_ring`.
                RoomEvent::DataReceived {
                    topic: Some(topic),
                    participant: Some(_),
                    ..
                } if [control::TOPIC, terminal::TOPIC, diagram::TOPIC, ring::TOPIC]
                    .contains(&topic.as_str()) => {}
                // Only the file, control, terminal, diagram and ring protocols authenticate
                // their data. Older apps drop diagram packets here.
                RoomEvent::DataReceived { .. }
                | RoomEvent::ChatMessage { .. }
                | RoomEvent::TranscriptionReceived { .. }
                | RoomEvent::SipDTMFReceived { .. }
                | RoomEvent::TextStreamOpened { .. }
                | RoomEvent::StreamHeaderReceived { .. }
                | RoomEvent::StreamChunkReceived { .. }
                | RoomEvent::StreamTrailerReceived { .. } => continue,
                RoomEvent::TrackSubscribed {
                    publication,
                    participant,
                    ..
                } if self.blocked.contains(participant.identity().as_str()) => {
                    publication.set_subscribed(false);
                    continue;
                }
                RoomEvent::TrackSubscribed { publication, .. }
                    if publication.encryption_type() != EncryptionType::Gcm =>
                {
                    publication.set_subscribed(false);
                    tracing::warn!("refused unencrypted voice track");
                    continue;
                }
                RoomEvent::TrackSubscribed {
                    publication,
                    participant,
                    ..
                } if publication.kind() == livekit::prelude::TrackKind::Audio
                    && !self.audio_wanted(participant, publication) =>
                {
                    publication.set_subscribed(false);
                    continue;
                }
                RoomEvent::TrackUnpublished {
                    publication,
                    participant,
                } => {
                    self.listening.remove(&publication.sid());
                    if publication.source() == TrackSource::Screenshare {
                        for audio in participant.track_publications().into_values() {
                            if track_name::decrypt(
                                &self.stream_names,
                                track_name::STREAM_AUDIO,
                                &audio.name(),
                            )
                            .is_some()
                            {
                                self.listening.remove(&audio.sid());
                            }
                        }
                    }
                    self.reconcile_audio();
                }
                RoomEvent::ParticipantDisconnected(participant) => {
                    self.listening
                        .retain(|_, (id, _)| id != &participant.identity());
                }
                RoomEvent::Reconnecting | RoomEvent::Reconnected => {
                    self.listening.clear();
                    self.reconcile_audio();
                }
                RoomEvent::TrackPublished { .. } => self.reconcile_audio(),
                RoomEvent::LocalTrackPublished { .. } | RoomEvent::LocalTrackRepublished { .. } => {
                    self.switch_senders();
                }
                _ => (),
            }
            return Some(event);
        }
    }

    /// Current local connection state.
    pub fn connection_state(&self) -> ConnectionState {
        self.room.connection_state()
    }

    /// Remote participants and their current display state, including local reconnects.
    pub fn participants(&self) -> Vec<(RemoteParticipant, VoiceState)> {
        let local = self.connection_state();
        self.room
            .remote_participants()
            .into_values()
            .map(|participant| {
                let state = match (local, participant.state()) {
                    (ConnectionState::Disconnected, _) | (_, ParticipantState::Disconnected) => {
                        VoiceState::Disconnected
                    }
                    (ConnectionState::Reconnecting, _) => VoiceState::Reconnecting,
                    (_, ParticipantState::Active) => VoiceState::Connected,
                    _ => VoiceState::Connecting,
                };
                (participant, state)
            })
            .collect()
    }

    /// Snapshot of subscribed encrypted audio tracks, grouped by device identity.
    pub fn remote_audio_tracks(&self) -> Vec<(ParticipantIdentity, TrackSid, RemoteAudioTrack)> {
        self.room
            .remote_participants()
            .into_values()
            .filter(|participant| !self.blocked.contains(participant.identity().as_str()))
            .flat_map(|participant| {
                let identity = participant.identity();
                participant.track_publications().into_iter().filter_map(
                    move |(sid, publication)| match publication.track() {
                        Some(RemoteTrack::Audio(track))
                            if publication.encryption_type() == EncryptionType::Gcm
                                && self.audio_wanted(&participant, &publication) =>
                        {
                            Some((identity.clone(), sid, track))
                        }
                        _ => None,
                    },
                )
            })
            .collect()
    }

    /// Publish a microphone. Feed PCM to the source after this call completes.
    pub async fn publish_audio(&self, source: NativeAudioSource) -> Result<LocalTrackPublication> {
        self.publish_audio_track("microphone", source, TrackSource::Microphone)
            .await
    }

    /// Whether this device publishes a microphone.
    pub fn has_microphone(&self) -> bool {
        (self.room.local_participant().track_publications().values())
            .any(|publication| publication.source() == TrackSource::Microphone)
    }

    /// Follow the local grant in this event, even if the SDK already received a newer grant.
    pub async fn sync_microphone(
        &self,
        permission: Option<&livekit_protocol::ParticipantPermission>,
        source: NativeAudioSource,
        muted: impl FnOnce() -> bool,
    ) -> Result<()> {
        if !allows_source(permission, livekit_protocol::TrackSource::Microphone) {
            // LiveKit stops forwarding the track, but the Rust SDK can retain the publication.
            let local = self.room.local_participant();
            for publication in local.track_publications().into_values() {
                if publication.source() == TrackSource::Microphone {
                    local.unpublish_track(&publication.sid()).await?;
                }
            }
        } else if self.can_publish() && !self.has_microphone() {
            self.publish_audio(source).await?;
            self.set_microphone_muted(muted());
        }
        Ok(())
    }

    /// Whether a new app or stream audio capture may start now.
    pub fn can_share_audio(&self) -> bool {
        self.can_publish_source(livekit_protocol::TrackSource::ScreenShareAudio)
    }

    /// A deny ends every shared sound publication, including ones the SDK retained.
    /// Return true on denial so the caller drops active captures and pending starts too.
    pub async fn stop_denied_shared_audio(
        &self,
        permission: Option<&livekit_protocol::ParticipantPermission>,
    ) -> bool {
        if allows_source(permission, livekit_protocol::TrackSource::ScreenShareAudio) {
            return false;
        }
        for publication in self
            .room
            .local_participant()
            .track_publications()
            .into_values()
        {
            if publication.source() == TrackSource::ScreenshareAudio
                && let Err(error) = self.unpublish_audio(&publication.sid()).await
            {
                tracing::warn!(%error, "stopping denied shared audio failed");
            }
        }
        true
    }

    /// Set the published microphone's mute state, leaving shared audio alone.
    pub fn set_microphone_muted(&self, muted: bool) {
        for publication in self
            .room
            .local_participant()
            .track_publications()
            .into_values()
        {
            if publication.source() == TrackSource::Microphone
                && let Some(track) = publication.track()
            {
                if muted {
                    track.mute();
                } else {
                    track.unmute();
                }
            }
        }
    }

    /// Advertise whether this device has deafened itself.
    pub async fn set_deafened(&self, deafened: bool) -> Result<()> {
        self.room
            .local_participant()
            .set_attributes(HashMap::from([(
                DEAFENED.into(),
                if deafened { "1" } else { "" }.into(),
            )]))
            .await?;
        Ok(())
    }

    /// Publish one app as a separate encrypted audio track. Feed PCM after this succeeds.
    pub async fn publish_app_audio(
        &self,
        name: &str,
        source: NativeAudioSource,
    ) -> Result<LocalTrackPublication> {
        let key = self
            .name_keys
            .get(&self.epoch)
            .context("missing current media key")?;
        let name = track_name::encrypt(key, track_name::APP_AUDIO, self.epoch, name)?;
        self.publish_audio_track(&name, source, TrackSource::ScreenshareAudio)
            .await
    }

    /// Publish one app (or all system audio) as part of our screen share: only people
    /// watching the share receive it. Feed PCM after this succeeds.
    pub async fn publish_stream_audio(
        &self,
        name: &str,
        source: NativeAudioSource,
    ) -> Result<LocalTrackPublication> {
        let key = self
            .stream_names
            .get(&self.epoch)
            .context("missing current media key")?;
        let name = track_name::encrypt(key, track_name::STREAM_AUDIO, self.epoch, name)?;
        // Keep it from people who don't watch before it exists.
        let _publishing = stream_audio::Publishing::start(&self.grants.grants.sound.publishing);
        self.grants.apply(false).await?;
        let publication = self
            .publish_audio_track(&name, source, TrackSource::ScreenshareAudio)
            .await?;
        // Stays restricted until we unpublish our last stream sound ourselves, also while
        // a bitrate change or a reconnect republishes it.
        self.grants.grants.sound.wanted.store(true, Relaxed);
        Ok(publication)
    }

    /// The display name for a subscribed app track, if this is app or stream audio.
    pub fn app_audio_name(&self, track: &RemoteAudioTrack) -> Option<String> {
        if track.source() != TrackSource::ScreenshareAudio {
            return None;
        }
        let name = track.name();
        Some(
            track_name::decrypt(&self.name_keys, track_name::APP_AUDIO, &name)
                .or_else(|| {
                    track_name::decrypt(&self.stream_names, track_name::STREAM_AUDIO, &name)
                })
                .unwrap_or_else(|| {
                    tracing::warn!("could not decrypt shared audio track name");
                    "Shared audio".into()
                }),
        )
    }

    async fn publish_audio_track(
        &self,
        name: &str,
        source: NativeAudioSource,
        kind: TrackSource,
    ) -> Result<LocalTrackPublication> {
        let track = livekit::prelude::LocalAudioTrack::create_audio_track(
            name,
            RtcAudioSource::Native(source),
        );
        let publication = self
            .room
            .local_participant()
            .publish_track(
                LocalTrack::Audio(track),
                TrackPublishOptions {
                    source: kind,
                    audio_encoding: Some(AudioEncoding {
                        max_bitrate: u64::from(self.audio_kbps) * 1000,
                    }),
                    dtx: self.audio_kbps <= MUSIC_AUDIO_KBPS,
                    ..Default::default()
                },
            )
            .await?;
        self.switch_senders();
        Ok(publication)
    }

    /// Use a new Opus bitrate. Tracks already published are republished to apply it, so
    /// their IDs change: the result pairs each old ID with its new one.
    pub async fn set_audio_kbps(&mut self, kbps: u32) -> Result<Vec<(TrackSid, TrackSid)>> {
        if kbps == self.audio_kbps {
            return Ok(Vec::new());
        }
        self.audio_kbps = kbps;
        let local = self.room.local_participant();
        let mut replaced = Vec::new();
        for publication in local.track_publications().into_values() {
            let Some(LocalTrack::Audio(track)) = publication.track() else {
                continue;
            };
            let RtcAudioSource::Native(source) = track.rtc_source() else {
                continue;
            };
            let muted = track.is_muted();
            let old = publication.sid();
            local.unpublish_track(&old).await?;
            let new = self
                .publish_audio_track(&publication.name(), source, publication.source())
                .await?;
            if muted && let Some(LocalTrack::Audio(track)) = new.track() {
                track.mute();
            }
            replaced.push((old, new.sid()));
        }
        Ok(replaced)
    }

    /// Stop an audio publication, such as one shared app, while keeping the voice session open.
    pub async fn unpublish_audio(&self, sid: &TrackSid) -> Result<()> {
        let local = self.room.local_participant();
        local.unpublish_track(sid).await?;
        let sound_left = local.track_publications().values().any(|p| {
            p.source() == TrackSource::ScreenshareAudio
                && track_name::decrypt(&self.stream_names, track_name::STREAM_AUDIO, &p.name())
                    .is_some()
        });
        if !sound_left {
            self.grants.grants.sound.wanted.store(false, Relaxed);
            self.grants.wake();
        }
        Ok(())
    }

    /// Poll WebRTC reports. Track bitrate is available after two samples.
    pub async fn stats(&mut self) -> Result<VoiceStats> {
        self.stats.snapshot(&self.room).await
    }

    /// Exercise the SDK's automatic signaling reconnect (headless e2e).
    pub async fn simulate_signal_reconnect(&self) -> Result<()> {
        self.room
            .simulate_scenario(SimulateScenario::SignalReconnect)
            .await?;
        Ok(())
    }

    /// Close this transport before replacing it; retained captures can feed the new room.
    pub async fn disconnect(&mut self) -> Result<()> {
        self._grants_task.0.abort();
        // Stop sending before cleanup can wait on a dead signaling connection.
        for publication in self
            .room
            .local_participant()
            .track_publications()
            .into_values()
        {
            if let Some(track) = publication.track() {
                track.mute();
            }
        }
        self.files.disconnect();
        if self.closing.is_none() {
            let room = self.room.clone();
            self.closing = Some(tokio::spawn(async move { room.close().await }));
        }
        let result = self.closing.as_mut().expect("started above").await;
        self.closing = None;
        match result? {
            Ok(()) | Err(livekit::RoomError::AlreadyClosed) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Disconnect from LiveKit and release media tracks.
    pub async fn leave(mut self) -> Result<()> {
        self.disconnect().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notice_without_a_roster_falls_back_to_asking() -> Result<()> {
        // Older servers send only the channel; the client then asks for the roster.
        assert_eq!(VoiceRoster::from_notice(None, None)?, None);
        assert_eq!(VoiceRoster::from_notice(None, Some(1))?, None);
        let people = [encode(&[7; 32])];
        assert_eq!(VoiceRoster::from_notice(Some(&people), None)?, None);
        assert_eq!(
            VoiceRoster::from_notice(Some(&people), Some(2))?,
            Some(VoiceRoster {
                people: vec![[7; 32]],
                unknown: 2,
            })
        );
        assert_eq!(
            VoiceRoster::from_notice(Some(&[]), Some(0))?,
            Some(VoiceRoster::default())
        );
        assert!(VoiceRoster::from_notice(Some(&["not an id".into()]), Some(0)).is_err());
        Ok(())
    }

    #[test]
    fn microphone_grant_follows_the_publish_flag_and_source_list() {
        use livekit_protocol::{
            ParticipantPermission,
            TrackSource::{Camera, Microphone},
        };
        let mut permission = ParticipantPermission {
            can_publish: true,
            ..Default::default()
        };
        assert!(allows_source(Some(&permission), Microphone));
        permission.can_publish_sources.push(Camera as i32);
        assert!(!allows_source(Some(&permission), Microphone));
        permission.can_publish_sources.push(Microphone as i32);
        assert!(allows_source(Some(&permission), Microphone));
        permission.can_publish = false;
        assert!(!allows_source(Some(&permission), Microphone));
        assert!(!allows_source(None, Microphone));
    }

    #[test]
    fn badges_follow_microphone_mute_and_exact_deafen_attribute() {
        use TrackSource::{Microphone, ScreenshareAudio};
        let status = |tracks: &[(TrackSource, bool)], deafened| {
            VoiceStatus::from_signals(tracks.iter().copied(), deafened)
        };
        assert_eq!(
            status(&[(Microphone, true), (ScreenshareAudio, false)], Some("1")),
            VoiceStatus {
                muted: true,
                deafened: true
            },
        );
        assert_eq!(
            status(&[(Microphone, false), (Microphone, true)], Some("")),
            VoiceStatus::default(),
        );
        assert_eq!(
            status(&[(ScreenshareAudio, true)], Some("true")),
            VoiceStatus::default(),
        );
        assert_eq!(
            status(&[], Some("1")),
            VoiceStatus {
                muted: false,
                deafened: true
            },
        );
    }

    #[test]
    fn media_key_binds_server_channel_and_epoch() {
        let channel_key = Zeroizing::new([4; 32]);
        let expected = media_key(&channel_key, &[1; 32], &[2; 32], 3);
        assert_eq!(expected, media_key(&channel_key, &[1; 32], &[2; 32], 3));
        assert_ne!(expected, media_key(&channel_key, &[5; 32], &[2; 32], 3));
        assert_ne!(expected, media_key(&channel_key, &[1; 32], &[5; 32], 3));
        assert_ne!(expected, media_key(&channel_key, &[1; 32], &[2; 32], 4));
    }

    #[test]
    fn installing_an_epoch_retires_every_other_slot() {
        let provider = KeyProvider::with_shared_key(
            KeyProviderOptions {
                ratchet_window_size: 0,
                ..Default::default()
            },
            vec![1; 32],
        );
        install_key(&provider, &Zeroizing::new([1; 32]), 1).unwrap();
        install_key(&provider, &Zeroizing::new([2; 32]), 2).unwrap();
        for slot in 0..16 {
            assert_eq!(provider.get_shared_key(slot), Some(vec![2; 32]));
        }
    }

    #[test]
    fn index_wraps_at_16() {
        assert_eq!(key_index(1), 1);
        assert_eq!(key_index(15), 15);
        assert_eq!(key_index(16), 0);
        assert_eq!(key_index(17), 1);
    }
}
