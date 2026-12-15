//! W06 key envelopes and encrypted metadata formats.

use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305, XNonce,
    aead::{Aead, Payload},
};
use ed25519_dalek::{Signature, Signer};
use hkdf::hmac::{Hmac, Mac};
use hpke::{
    Deserializable, Kem, OpModeR, OpModeS, Serializable,
    aead::ChaCha20Poly1305,
    kdf::HkdfSha256,
    kem::{X25519HkdfSha256, XWing},
    single_shot_open, single_shot_seal_with_rng,
};
use rand::{SeedableRng, rngs::StdRng};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use thiserror::Error;
use zeroize::Zeroizing;

use crate::{
    auth::{decode, encode},
    identity::{DeviceCertificate, DeviceIdentity, IdentityError, PqCertificate, random_bytes},
};

type Dh = X25519HkdfSha256;
pub type Key = Zeroizing<[u8; 32]>;
pub const SMALL_METADATA: usize = 1024;
pub const IMAGE_CIPHERTEXT: usize = 256 * 1024;
const NONCE: usize = 24;
const TAG: usize = 16;
const HEADER: usize = 8 + NONCE;
/// The largest avatar, server icon or server emoji that still seals within `IMAGE_CIPHERTEXT`.
pub const IMAGE_PLAINTEXT: usize = IMAGE_CIPHERTEXT - HEADER - TAG;
pub const INVITE_BYTES: usize = NONCE + 8 + 32 + TAG;
/// A classic envelope: X25519 enc, the sealed 32-byte key, and the sender's signature.
pub const CLASSIC_ENVELOPE_LEN: usize = 32 + 32 + TAG + 64;
/// A hybrid envelope's first byte. Classic envelopes have no version byte.
const HYBRID: u8 = 0x02;
const XWING_ENC: usize = 1120;
/// A hybrid envelope: version, X-Wing enc, the sealed 32-byte key, and the sender's
/// signature.
pub const HYBRID_ENVELOPE_LEN: usize = 1 + XWING_ENC + 32 + TAG + 64;

#[derive(Debug, Error)]
pub enum KeyError {
    #[error("invalid key record")]
    Encoding,
    #[error("invalid envelope signature")]
    Signature,
    #[error("key encryption or authentication failed")]
    Authentication,
    #[error("key does not match the epoch commitment")]
    Commitment,
    #[error(transparent)]
    Randomness(#[from] IdentityError),
}

pub fn random_key() -> Result<Key, KeyError> {
    let mut key = Key::new([0; 32]);
    random_bytes(key.as_mut())?;
    Ok(key)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Space = 1,
    Channel = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Scope {
    pub kind: Kind,
    #[serde(with = "wire_id")]
    pub id: [u8; 32],
}

pub(crate) mod wire_id {
    use super::*;

    pub fn serialize<S: serde::Serializer>(id: &[u8; 32], out: S) -> Result<S::Ok, S::Error> {
        out.serialize_str(&encode(id))
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(input: D) -> Result<[u8; 32], D::Error> {
        decode(&String::deserialize(input)?).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyNeed {
    pub scope: Scope,
    pub epoch: i64,
    pub device: String,
}

/// Owner-qualified device keys in bytewise string order. Envelopes commit to the whole set.
pub type Excluded = std::collections::BTreeSet<String>;

/// A root can only exclude its own certificate for a device signing key.
pub fn exclusion_id(owner: &[u8], device: &[u8]) -> String {
    format!("{}.{}", encode(owner), encode(device))
}

pub fn certificate_id(cert: &DeviceCertificate) -> String {
    exclusion_id(cert.person_id(), cert.signing_key().as_bytes())
}

#[derive(Clone, Serialize, Deserialize)]
pub struct WrappedKey {
    #[serde(flatten)]
    pub need: KeyNeed,
    pub sender: String,
    #[serde(with = "wire_id")]
    pub commitment: [u8; 32],
    pub envelope: String,
    #[serde(default, skip_serializing_if = "Excluded::is_empty")]
    pub excluded: Excluded,
}

#[derive(Serialize, Deserialize)]
pub struct ScopeState {
    pub scope: Scope,
    pub epoch: i64,
    pub rotate: bool,
    #[serde(default, skip_serializing_if = "Excluded::is_empty")]
    pub excluded: Excluded,
}

#[derive(Serialize, Deserialize)]
pub struct KeyState {
    #[serde(default)]
    pub supports_exclusions: bool,
    /// Base64url person ID and root-signed revocation record, for current members.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub revocations: Vec<(String, String)>,
    pub scopes: Vec<ScopeState>,
    pub envelopes: Vec<WrappedKey>,
    pub pending: Vec<KeyNeed>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    KeysNeeded(KeyNeed),
    RotateNeeded {
        scope: Scope,
    },
    MemberChanged {
        person: String,
        device: Option<String>,
        /// Set when only this member's profile changed: clients update that one member
        /// instead of reloading keys and the directory. Older servers leave it out.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<Box<MemberProfile>>,
    },
    ChannelChanged {
        /// Set when only this part of the server changed, so clients reload just that.
        /// Without it, reload everything.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        part: Option<Part>,
    },
    /// Someone joined or left a voice channel. Newer servers include who is in it now,
    /// as `GET /v1/voice/{channel}/participants` would; without it, ask that.
    VoiceChanged {
        channel: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        people: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unknown: Option<usize>,
    },
    /// A moderator moved these devices from one voice channel to another. Sent only to them.
    VoiceMoved {
        devices: Vec<String>,
        from: String,
        to: String,
    },
    DmCreated {
        channel: String,
    },
    MessageCreated {
        channel: String,
        id: String,
        /// The new record itself, so readers need not fetch it. Missing from older servers
        /// and when it would not fit older clients' 4 KiB frame limit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        record: Option<Box<crate::messages::MessageRecord>>,
    },
    MessageDeleted {
        channel: String,
        id: String,
    },
    LiveFileAccepted {
        channel: String,
        device: String,
        acceptance: crate::messages::LiveFileAcceptance,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        data: bool,
    },
    Resync,
}

impl Event {
    /// A profile or listing edit that changes no keys and no access: receivers skip the key
    /// sync and the server skips its access recheck.
    pub fn keeps_access(&self) -> bool {
        match self {
            Self::MemberChanged { profile, .. } => profile.is_some(),
            Self::ChannelChanged { part } => part.is_some_and(|part| part != Part::Other),
            _ => false,
        }
    }
}

/// Upper bound for a notice older apps can read: they cap event frames at 4 KiB.
pub const MAX_INLINE_EVENT_BYTES: usize = 3800;

/// A member's profile as `GET /v1/members` lists it, without presence and roles.
/// Names and bios stay ciphertext; the picture is fetched by its hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberProfile {
    pub display_name_ct: Option<String>,
    pub avatar_hash: Option<String>,
    pub bio_ct: Option<String>,
    /// A custom status (#774), sealed as [`Metadata::Status`]. Absent from older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_ct: Option<String>,
    /// Their local time as a UTC offset (#779), sealed as [`Metadata::LocalTime`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_time_ct: Option<String>,
    /// Their generated banner's settings (#782), sealed as [`Metadata::Banner`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banner_ct: Option<String>,
    /// A hash of their uploaded banner picture (#813), to fetch it only when it changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub banner_picture_hash: Option<String>,
    /// Their guestbook at a glance (#786). Absent from older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guestbook: Option<crate::guestbook::State>,
    pub hide_offline: bool,
    pub avatar_initialized: bool,
    pub voice_muted: bool,
    /// While a moderator has them in a timeout: when it ends, in unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_until: Option<i64>,
}

/// The part of the server a `channel_changed` notice touched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Part {
    /// Channel and category names, topics, order, settings and focus mode: the catalog.
    Channels,
    /// Server name, description, icon and system messages setting.
    Space,
    Emoji,
    Calendar,
    /// Lockdown (#665): whether new people may join. Apps whose person may change it reload
    /// it; older apps read it as `Other`.
    Lockdown,
    /// A part this app doesn't know yet, from a newer server: reload everything.
    #[serde(other)]
    Other,
}

#[derive(Serialize, Deserialize)]
pub struct MemberDevice {
    pub person: String,
    pub certificate: String,
    /// The first 16 bytes of SHA-256 over the device's PQ tail, if it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pq_id: Option<String>,
}

/// Devices whose PQ tails `POST /v1/member-devices/pq` may ask for at once.
pub const PQ_BATCH: usize = 64;

/// `POST /v1/member-devices/pq`: up to `PQ_BATCH` device signing keys.
#[derive(Serialize, Deserialize)]
pub struct PqRequest {
    pub devices: Vec<String>,
}

/// One device's PQ tail; devices without one are left out of the reply.
#[derive(Serialize, Deserialize)]
pub struct PqTail {
    pub device: String,
    pub pq: String,
}

#[derive(Clone, Copy)]
pub struct EnvelopeContext {
    pub server_id: [u8; 32],
    pub scope: Scope,
    pub epoch: i64,
    pub commitment: [u8; 32],
}

impl EnvelopeContext {
    pub fn new(server_id: [u8; 32], scope: Scope, epoch: i64, key: &Key) -> Self {
        let mut context = Self {
            server_id,
            scope,
            epoch,
            commitment: [0; 32],
        };
        context.commitment = context.key_mac(key).finalize().into_bytes().into();
        context
    }

    /// For a DM epoch: the commitment also names the two people (`dm_pair`), so a
    /// key made for one pair can't pass as another's.
    pub fn new_dm(
        server_id: [u8; 32],
        scope: Scope,
        epoch: i64,
        key: &Key,
        pair: [[u8; 32]; 2],
    ) -> Self {
        let mut context = Self::new(server_id, scope, epoch, key);
        context.commitment = context.dm_mac(key, pair).finalize().into_bytes().into();
        context
    }

    fn key_mac(&self, key: &Key) -> Hmac<Sha256> {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key.as_ref())
            .expect("HMAC accepts any key length");
        mac.update(b"rusttalk-key-commit-v1");
        mac.update(&self.server_id);
        mac.update(&[self.scope.kind as u8]);
        mac.update(&self.scope.id);
        mac.update(&self.epoch.to_be_bytes());
        mac
    }

    fn dm_mac(&self, key: &Key, pair: [[u8; 32]; 2]) -> Hmac<Sha256> {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key.as_ref())
            .expect("HMAC accepts any key length");
        mac.update(b"rusttalk-dm-key-commit-v1");
        mac.update(&self.server_id);
        mac.update(&[self.scope.kind as u8]);
        mac.update(&self.scope.id);
        mac.update(&self.epoch.to_be_bytes());
        mac.update(&pair[0]);
        mac.update(&pair[1]);
        mac
    }

    /// Whether this envelope's commitment is the DM commitment of `key` for `pair`.
    pub fn commits_dm(&self, key: &Key, pair: [[u8; 32]; 2]) -> bool {
        self.dm_mac(key, pair)
            .verify_slice(&self.commitment)
            .is_ok()
    }

    /// Bind the sender-signed commitment (including a DM's pair) to the destinations
    /// that must never receive this key, even from clients shown a stale directory.
    pub fn excluding(mut self, devices: &Excluded) -> Self {
        if !devices.is_empty() {
            use sha2::Digest;
            let mut hash = Sha256::new();
            hash.update(b"rusttalk-excluded-devices-v1");
            hash.update(self.commitment);
            for device in devices {
                hash.update(device.as_bytes());
                hash.update([0]);
            }
            self.commitment = hash.finalize().into();
        }
        self
    }

    fn info(&self, recipient: &[u8; 32]) -> Vec<u8> {
        self.info_in(b"rusttalk-envelope-v1", recipient)
    }

    /// The same fields as `info`, under the hybrid envelope's own domain.
    fn hybrid_info(&self, recipient: &[u8; 32]) -> Vec<u8> {
        self.info_in(b"rusttalk-envelope-v2", recipient)
    }

    fn info_in(&self, domain: &[u8], recipient: &[u8; 32]) -> Vec<u8> {
        [
            domain,
            &self.server_id,
            &[self.scope.kind as u8],
            &self.scope.id,
            &self.epoch.to_be_bytes(),
            recipient,
        ]
        .concat()
    }

    pub fn wrap(
        &self,
        key: &Key,
        recipient: &DeviceCertificate,
        sender: &DeviceIdentity,
    ) -> Result<Vec<u8>, KeyError> {
        if self.epoch <= 0 {
            return Err(KeyError::Encoding);
        }
        let info = self.info(recipient.signing_key().as_bytes());
        let public = <Dh as Kem>::PublicKey::from_bytes(recipient.agreement_key())
            .map_err(|_| KeyError::Encoding)?;
        let mut rng = StdRng::from_seed(*random_key()?);
        let (enc, ciphertext) = single_shot_seal_with_rng::<ChaCha20Poly1305, HkdfSha256, Dh>(
            &OpModeS::Base,
            &public,
            &info,
            key.as_ref(),
            &[],
            &mut rng,
        )
        .map_err(|_| KeyError::Authentication)?;
        let mut bytes = [enc.to_bytes().as_slice(), ciphertext.as_slice()].concat();
        let signature = sender
            .signing_key
            .sign(&[info.as_slice(), &self.commitment, &bytes].concat());
        bytes.extend_from_slice(&signature.to_bytes());
        Ok(bytes)
    }

    /// Like `wrap`, but hybrid post-quantum: HPKE with X-Wing (ML-KEM-768 + X25519) to the
    /// recipient's v3 certificate, so the key stays safe if either half holds. The format is
    /// `0x02 || enc (1,120) || ciphertext (48) || signature (64)`; the signature covers
    /// `hybrid_info || commitment || 0x02 || enc || ciphertext`.
    pub fn wrap_hybrid(
        &self,
        key: &Key,
        recipient: &PqCertificate,
        sender: &DeviceIdentity,
    ) -> Result<Vec<u8>, KeyError> {
        if self.epoch <= 0 {
            return Err(KeyError::Encoding);
        }
        let info = self.hybrid_info(recipient.certificate.signing_key().as_bytes());
        let mut rng = StdRng::from_seed(*random_key()?);
        let (enc, ciphertext) = single_shot_seal_with_rng::<ChaCha20Poly1305, HkdfSha256, XWing>(
            &OpModeS::Base,
            recipient.xwing_key(),
            &info,
            key.as_ref(),
            &[],
            &mut rng,
        )
        .map_err(|_| KeyError::Authentication)?;
        let mut bytes = [&[HYBRID], enc.to_bytes().as_slice(), &ciphertext].concat();
        let signature = sender
            .signing_key
            .sign(&[info.as_slice(), &self.commitment, &bytes].concat());
        bytes.extend_from_slice(&signature.to_bytes());
        Ok(bytes)
    }

    /// Check the sender's signature on a classic or hybrid envelope, told apart by length
    /// and the hybrid version byte.
    pub fn verify(
        &self,
        recipient: &[u8; 32],
        sender: &DeviceCertificate,
        bytes: &[u8],
    ) -> Result<(), KeyError> {
        if self.epoch <= 0 {
            return Err(KeyError::Encoding);
        }
        let info = match (bytes.len(), bytes.first()) {
            (CLASSIC_ENVELOPE_LEN, _) => self.info(recipient),
            (HYBRID_ENVELOPE_LEN, Some(&HYBRID)) => self.hybrid_info(recipient),
            _ => return Err(KeyError::Encoding),
        };
        let (sealed, signature) = bytes.split_last_chunk().ok_or(KeyError::Encoding)?;
        sender
            .signing_key()
            .verify_strict(
                &[info.as_slice(), &self.commitment, sealed].concat(),
                &Signature::from_bytes(signature),
            )
            .map_err(|_| KeyError::Signature)
    }

    pub fn unwrap(
        &self,
        recipient: &DeviceIdentity,
        sender: &DeviceCertificate,
        bytes: &[u8],
    ) -> Result<Key, KeyError> {
        let key = self.open(recipient, sender, bytes)?;
        self.key_mac(&key)
            .verify_slice(&self.commitment)
            .map_err(|_| KeyError::Commitment)?;
        Ok(key)
    }

    /// Verify and decrypt an envelope, leaving the commitment check to the caller
    /// (`unwrap` for the plain one, `commits_dm` for a DM's).
    pub fn open(
        &self,
        recipient: &DeviceIdentity,
        sender: &DeviceCertificate,
        bytes: &[u8],
    ) -> Result<Key, KeyError> {
        let device = recipient.certificate.signing_key().as_bytes();
        self.verify(device, sender, bytes)?;
        if bytes.len() == HYBRID_ENVELOPE_LEN {
            let (enc, ciphertext) = bytes[1..HYBRID_ENVELOPE_LEN - 64].split_at(XWING_ENC);
            return open_sealed::<XWing>(
                &recipient.xwing_secret(),
                enc,
                &self.hybrid_info(device),
                ciphertext,
            );
        }
        let secret = <Dh as Kem>::PrivateKey::from_bytes(recipient.agreement_key.as_bytes())
            .map_err(|_| KeyError::Encoding)?;
        open_sealed::<Dh>(&secret, &bytes[..32], &self.info(device), &bytes[32..80])
    }

    /// Whether this envelope's commitment is the plain (non-DM) one for `key`.
    pub fn commits(&self, key: &Key) -> bool {
        self.key_mac(key).verify_slice(&self.commitment).is_ok()
    }
}

/// Open one HPKE base-mode seal of a 32-byte key with empty AAD.
fn open_sealed<K: Kem>(
    secret: &K::PrivateKey,
    enc: &[u8],
    info: &[u8],
    ciphertext: &[u8],
) -> Result<Key, KeyError> {
    let enc = K::EncappedKey::from_bytes(enc).map_err(|_| KeyError::Encoding)?;
    let key = Zeroizing::new(
        single_shot_open::<ChaCha20Poly1305, HkdfSha256, K>(
            &OpModeR::Base,
            secret,
            &enc,
            info,
            ciphertext,
            &[],
        )
        .map_err(|_| KeyError::Authentication)?,
    );
    Ok(Key::new(
        key.as_slice().try_into().map_err(|_| KeyError::Encoding)?,
    ))
}

/// The two people of a DM in a fixed order, as DM commitments name them.
pub fn dm_pair(a: [u8; 32], b: [u8; 32]) -> [[u8; 32]; 2] {
    if a <= b { [a, b] } else { [b, a] }
}

#[derive(Clone, Copy)]
pub enum Metadata {
    ServerName = 1,
    ServerDescription,
    ServerIcon,
    ChannelName,
    ChannelTopic,
    CategoryName,
    RoleName,
    DisplayName,
    Avatar,
    EmojiName,
    EmojiImage,
    /// A role's colour and whether it is listed separately; see the client's role display.
    RoleDisplay,
    /// A member's profile bio: a few lines of plain text.
    Bio,
    EmojiPackName,
    SystemMessages,
    /// Why a moderator timed a member out; the member's person ID is the metadata ID.
    TimeoutReason,
    /// A member's custom status: a short line and when it clears (#774).
    Status,
    /// A member's UTC offset for showing their local time (#779).
    LocalTime,
    /// A member's generated banner: style, palette, seed and sliders (#782).
    Banner,
    /// A note in a member's guestbook (#786), under `guestbook::note_id`.
    GuestbookNote,
    /// A member's uploaded banner picture (#813), re-encoded by their app.
    BannerPicture,
}

impl Metadata {
    fn limit(self) -> usize {
        match self {
            Self::ServerIcon | Self::Avatar | Self::EmojiImage | Self::BannerPicture => {
                IMAGE_CIPHERTEXT
            }
            // W05 roles already have a 512-byte storage limit.
            Self::RoleName => 512,
            _ => SMALL_METADATA + HEADER + TAG,
        }
    }

    fn aad(self, server_id: &[u8; 32], id: &[u8], epoch: i64) -> Result<Vec<u8>, KeyError> {
        let len = u8::try_from(id.len()).map_err(|_| KeyError::Encoding)?;
        if len == 0 || epoch <= 0 {
            return Err(KeyError::Encoding);
        }
        Ok([
            b"rusttalk-meta-v1".as_slice(),
            server_id,
            &[self as u8, len],
            id,
            &epoch.to_be_bytes(),
        ]
        .concat())
    }

    pub fn epoch(self, bytes: &[u8]) -> Result<i64, KeyError> {
        if !(HEADER + TAG..=self.limit()).contains(&bytes.len()) {
            return Err(KeyError::Encoding);
        }
        let epoch = i64::from_be_bytes(*bytes.first_chunk().ok_or(KeyError::Encoding)?);
        if epoch <= 0 {
            return Err(KeyError::Encoding);
        }
        Ok(epoch)
    }

    pub fn seal(
        self,
        server_id: &[u8; 32],
        id: &[u8],
        epoch: i64,
        key: &Key,
        clear: &[u8],
    ) -> Result<Vec<u8>, KeyError> {
        if clear.len() > self.limit() - HEADER - TAG {
            return Err(KeyError::Encoding);
        }
        let ciphertext = seal(key, &self.aad(server_id, id, epoch)?, clear)?;
        Ok([epoch.to_be_bytes().as_slice(), &ciphertext].concat())
    }

    pub fn open(
        self,
        server_id: &[u8; 32],
        id: &[u8],
        key: &Key,
        bytes: &[u8],
    ) -> Result<Vec<u8>, KeyError> {
        let epoch = self.epoch(bytes)?;
        open(key, &self.aad(server_id, id, epoch)?, &bytes[8..])
    }
}

pub(crate) fn seal(key: &Key, aad: &[u8], msg: &[u8]) -> Result<Vec<u8>, KeyError> {
    let mut nonce = [0; NONCE];
    random_bytes(&mut nonce)?;
    let ct = XChaCha20Poly1305::new(&(**key).into())
        .encrypt(&nonce.into(), Payload { msg, aad })
        .map_err(|_| KeyError::Authentication)?;
    Ok([nonce.as_slice(), &ct].concat())
}

pub(crate) fn open(key: &Key, aad: &[u8], bytes: &[u8]) -> Result<Vec<u8>, KeyError> {
    let (nonce, msg) = bytes
        .split_first_chunk::<NONCE>()
        .ok_or(KeyError::Encoding)?;
    XChaCha20Poly1305::new(&(**key).into())
        .decrypt(&XNonce::from(*nonce), Payload { msg, aad })
        .map_err(|_| KeyError::Authentication)
}

/// Local cache files have a separate authentication domain from network records.
pub fn seal_cache(key: &Key, scope: &[u8], data: &[u8]) -> Result<Vec<u8>, KeyError> {
    seal(key, &[b"rusttalk-local-cache-v1", scope].concat(), data)
}

pub fn open_cache(key: &Key, scope: &[u8], data: &[u8]) -> Result<Vec<u8>, KeyError> {
    open(key, &[b"rusttalk-local-cache-v1", scope].concat(), data)
}

pub fn seal_invite(
    server: &[u8; 32],
    epoch: i64,
    key: &Key,
    link: &Key,
) -> Result<Vec<u8>, KeyError> {
    if epoch <= 0 {
        return Err(KeyError::Encoding);
    }
    let mut clear = Zeroizing::new([0; 40]);
    clear[..8].copy_from_slice(&epoch.to_be_bytes());
    clear[8..].copy_from_slice(key.as_ref());
    seal(
        link,
        &[b"rusttalk-invite-v1".as_slice(), server].concat(),
        clear.as_ref(),
    )
}

pub fn open_invite(server: &[u8; 32], link: &Key, bytes: &[u8]) -> Result<(i64, Key), KeyError> {
    if bytes.len() != INVITE_BYTES {
        return Err(KeyError::Encoding);
    }
    let clear = Zeroizing::new(open(
        link,
        &[b"rusttalk-invite-v1".as_slice(), server].concat(),
        bytes,
    )?);
    let (epoch, key) = clear.split_first_chunk().ok_or(KeyError::Encoding)?;
    let epoch = i64::from_be_bytes(*epoch);
    if epoch <= 0 {
        return Err(KeyError::Encoding);
    }
    Ok((
        epoch,
        Key::new(key.try_into().map_err(|_| KeyError::Encoding)?),
    ))
}

#[cfg(test)]
mod tests;
