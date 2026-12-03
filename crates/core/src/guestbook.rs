//! Guestbooks (#786): short notes from others on the back of a member's profile card,
//! one per writer, kept on the server they were written on. Notes are sealed as
//! [`Metadata::GuestbookNote`](crate::keys::Metadata::GuestbookNote) under [`note_id`]
//! and signed by the writer's device, so neither the server nor anyone else holding the
//! space key can move a note to another guestbook or pass it off as someone else's.

use ed25519_dalek::{Signature, Signer, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::{
    identity::{DeviceCertificate, DeviceIdentity},
    keys::{KeyError, Metadata},
};

/// Differs from every other signed domain, so a note signature passes for nothing else.
const DOMAIN: &[u8] = b"rusttalk-guestbook-note-v1";
pub const SIGNATURE_BYTES: usize = 64;

/// The most characters in one note.
pub const NOTE_CHARS: usize = 140;
/// The most notes a guestbook shows.
pub const MAX_SHOWN: u32 = 20;
/// The most notes waiting for the owner's approval at once.
pub const MAX_WAITING: u32 = 20;
/// Waiting notes the owner never approved go after this many seconds (30 days).
pub const WAITING_SECONDS: i64 = 30 * 86_400;

/// Who may write in a member's guestbook.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Nobody writes, and nobody but the owner sees the notes.
    Off,
    /// New notes wait until the owner approves them.
    #[default]
    Approve,
    /// New notes show right away.
    Open,
    /// From a newer server; apps treat it as off.
    #[serde(other)]
    Unknown,
}

/// A guestbook at a glance, in the member list and `member_changed` notices.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub mode: Mode,
    /// Notes others see (0 while the guestbook is off).
    pub shown: u32,
    /// Goes up on every change, waiting notes included, so apps know when to refetch.
    pub rev: i64,
}

/// One note as `GET /v1/members/{owner}/guestbook` lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    /// The writer's person ID, base64url.
    pub writer: String,
    pub note_ct: String,
    /// When it was written or last changed, in unix seconds.
    pub written_at: i64,
    /// Waiting notes are listed only to the owner and their writer.
    pub approved: bool,
    /// The device that signed it, base64url.
    pub writer_device: String,
    /// That device's root-signed certificate, base64url.
    pub certificate: String,
    /// The writer device's signature over [`signed`], base64url.
    pub signature: String,
}

/// The metadata ID a note is sealed under: the owner's and then the writer's person ID.
pub fn note_id(owner: &[u8; 32], writer: &[u8; 32]) -> [u8; 64] {
    let mut id = [0; 64];
    id[..32].copy_from_slice(owner);
    id[32..].copy_from_slice(writer);
    id
}

/// What the writer's device signs: everything that places the note, and its ciphertext,
/// whose sealed header carries the epoch.
pub fn signed(
    server_id: &[u8; 32],
    owner: &[u8; 32],
    writer: &[u8; 32],
    device: &[u8; 32],
    note_ct: &[u8],
) -> Result<Vec<u8>, KeyError> {
    let epoch = Metadata::GuestbookNote.epoch(note_ct)?;
    Ok([
        DOMAIN,
        server_id,
        owner,
        writer,
        device,
        &epoch.to_be_bytes(),
        note_ct,
    ]
    .concat())
}

/// Sign my sealed note for `owner`'s guestbook with this device.
pub fn sign(
    identity: &DeviceIdentity,
    server_id: &[u8; 32],
    owner: &[u8; 32],
    note_ct: &[u8],
) -> Result<[u8; SIGNATURE_BYTES], KeyError> {
    let cert = &identity.certificate;
    let device = cert.signing_key().to_bytes();
    let message = signed(server_id, owner, cert.person_id(), &device, note_ct)?;
    Ok(identity.signing_key.sign(&message).to_bytes())
}

/// Check that `device` signed `writer`'s sealed note for `owner`'s guestbook.
pub fn verify(
    device: &VerifyingKey,
    server_id: &[u8; 32],
    owner: &[u8; 32],
    writer: &[u8; 32],
    note_ct: &[u8],
    signature: &[u8],
) -> Result<(), KeyError> {
    let signature: &[u8; SIGNATURE_BYTES] =
        signature.try_into().map_err(|_| KeyError::Signature)?;
    let message = signed(server_id, owner, writer, device.as_bytes(), note_ct)?;
    device
        .verify_strict(&message, &Signature::from_bytes(signature))
        .map_err(|_| KeyError::Signature)
}

/// Check a note's certified writer device and signature: the root signed the
/// certificate, so it needs no trust in the server that sent it.
pub fn verify_certified(
    certificate: &DeviceCertificate,
    server_id: &[u8; 32],
    owner: &[u8; 32],
    writer: &[u8; 32],
    note_ct: &[u8],
    signature: &[u8],
) -> Result<(), KeyError> {
    if certificate.person_id() != writer {
        return Err(KeyError::Signature);
    }
    verify(
        certificate.signing_key(),
        server_id,
        owner,
        writer,
        note_ct,
        signature,
    )
}

/// The server refused a guestbook change, with its error code such as `guestbook_full`.
#[derive(Debug, thiserror::Error)]
#[error("guestbook change refused ({status}): {code}")]
pub struct Refused {
    pub status: u16,
    pub code: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_modes_read_as_unknown_and_states_default_to_approval() {
        let mode: Mode = serde_json::from_str("\"friends_only\"").unwrap();
        assert_eq!(mode, Mode::Unknown);
        let state: State = serde_json::from_str(r#"{"mode":"open","shown":2,"rev":7}"#).unwrap();
        assert_eq!(state.mode, Mode::Open);
        assert_eq!(State::default().mode, Mode::Approve);
        assert_ne!(note_id(&[1; 32], &[2; 32]), note_id(&[2; 32], &[1; 32]));
    }

    #[test]
    fn only_the_writers_device_signs_a_note_for_one_place() {
        let ann = DeviceIdentity::create("test").expect("test identity").1;
        let bo = DeviceIdentity::create("test").expect("test identity").1;
        let (server, owner) = ([3; 32], *bo.certificate.person_id());
        let key = crate::keys::random_key().unwrap();
        let writer = *ann.certificate.person_id();
        let note = Metadata::GuestbookNote
            .seal(&server, &note_id(&owner, &writer), 1, &key, b"hi")
            .unwrap();
        let signature = sign(&ann, &server, &owner, &note).unwrap();
        let check = |cert: &DeviceCertificate, server: &[u8; 32], owner, writer, note: &[u8]| {
            verify_certified(cert, server, owner, writer, note, &signature).is_ok()
        };
        assert!(check(&ann.certificate, &server, &owner, &writer, &note));
        // As apps get it: the certificate's bytes, checked against the root.
        let bytes = ann.certificate.public_bytes().unwrap();
        let listed = DeviceCertificate::verify_public(writer, bytes).unwrap();
        assert!(check(&listed, &server, &owner, &writer, &note));
        assert!(DeviceCertificate::verify_public(owner, bytes).is_err());
        // Another member's device, guestbook, server or ciphertext doesn't verify.
        let bob = *bo.certificate.person_id();
        assert!(!check(&bo.certificate, &server, &owner, &bob, &note));
        assert!(!check(&ann.certificate, &server, &owner, &bob, &note));
        assert!(!check(&ann.certificate, &server, &writer, &writer, &note));
        assert!(!check(&ann.certificate, &[4; 32], &owner, &writer, &note));
        let mut changed = note.clone();
        *changed.last_mut().unwrap() ^= 1;
        assert!(!check(&ann.certificate, &server, &owner, &writer, &changed));
        assert!(
            verify_certified(&ann.certificate, &server, &owner, &writer, &note, &[0; 3]).is_err()
        );
    }
}
