use std::time::{SystemTime, SystemTimeError, UNIX_EPOCH};

use bip39::{Language, Mnemonic};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use hkdf::Hkdf;
use hpke::{Deserializable, Kem, Serializable, kem::XWing};
use rand::{
    SeedableRng, TryRng,
    rngs::{StdRng, SysRng},
    seq::index,
};
use sha2::{Digest, Sha256};
use thiserror::Error;
use x25519_dalek::{PublicKey as AgreementPublicKey, StaticSecret};
use zeroize::Zeroizing;

const WORD_COUNT: usize = 24;
const MAX_DEVICE_NAME_BYTES: usize = 64;
const CERT_DOMAIN: &[u8] = b"rusttalk-device-cert-v1";
const PUBLIC_CERT_DOMAIN: &[u8] = b"rusttalk-device-cert-v2";
const LOCAL_CERT_DOMAIN: &[u8] = b"rusttalk-device-local-v2";
/// The length of a public (v2) device certificate.
pub const PUBLIC_CERT_LEN: usize = PUBLIC_CERT_DOMAIN.len() + 32 + 32 + 8 + 32 + 64;
const REVOCATION_DOMAIN: &[u8] = b"rusttalk-device-revocation-v1";
const PQ_DOMAIN: &[u8] = b"rusttalk-device-pq-v1";
const XWING_SEED_INFO: &[u8] = b"rusttalk device xwing v1";
/// An X-Wing public key: ML-KEM-768 (1,184 bytes) followed by X25519 (32 bytes).
pub const XWING_PUBLIC_LEN: usize = 1184 + 32;
/// The length of a v3 device certificate: the v2 certificate, then the PQ tail
/// (domain, X-Wing public key, device signature). Not used yet (#797).
pub const PQ_CERT_LEN: usize = PUBLIC_CERT_LEN + PQ_DOMAIN.len() + XWING_PUBLIC_LEN + 64;

pub type XWingPublicKey = <XWing as Kem>::PublicKey;
type XWingSecretKey = <XWing as Kem>::PrivateKey;

pub type PersonId = [u8; 32];

#[derive(Debug, Error)]
pub enum IdentityError {
    #[error("expected 24 valid English BIP-39 words")]
    InvalidWords,
    #[error("could not read randomness from the operating system")]
    Randomness,
    #[error("system clock is before the Unix epoch")]
    Clock(#[from] SystemTimeError),
    #[error("device name must be 1 to 64 UTF-8 bytes")]
    InvalidDeviceName,
    #[error("legacy certificate: add this device again using the recovery words")]
    LegacyCertificate,
    #[error("invalid identity record encoding")]
    InvalidEncoding,
    #[error("invalid device or root public key")]
    InvalidPublicKey,
    #[error("invalid root signature")]
    InvalidSignature,
    #[error("device keys do not match the certificate")]
    KeyMismatch,
}

pub struct DeviceIdentity {
    pub signing_key: SigningKey,
    pub agreement_key: StaticSecret,
    pub sync_key: Zeroizing<[u8; 32]>,
    pub certificate: DeviceCertificate,
}

impl DeviceIdentity {
    /// A local encryption key available only after unlocking this device.
    pub fn cache_key(&self) -> Zeroizing<[u8; 32]> {
        let mut key = Zeroizing::new([0; 32]);
        Hkdf::<Sha256>::new(None, self.agreement_key.as_bytes())
            .expand(b"rusttalk local cache v1", key.as_mut())
            .expect("32-byte HKDF output");
        key
    }

    /// This device's X-Wing secret key. It is derived from the Ed25519 seed, so nothing new
    /// is stored and older app versions still load the same keychain entry. Never derive it
    /// from the X25519 secret: that public key is in the certificate, so a quantum attacker
    /// could recover the secret. The Ed25519 public key only reveals a scalar made by
    /// SHA-512 of the seed, which says nothing about the seed itself.
    pub(crate) fn xwing_secret(&self) -> XWingSecretKey {
        let mut seed = Zeroizing::new([0; 32]);
        Hkdf::<Sha256>::new(None, self.signing_key.as_bytes())
            .expand(XWING_SEED_INFO, seed.as_mut())
            .expect("32-byte HKDF output");
        // An X-Wing secret key is its 32-byte seed; it wipes itself when dropped.
        XWingSecretKey::from_bytes(seed.as_ref()).expect("any 32 bytes are an X-Wing seed")
    }

    /// This device's v3 certificate: the root-signed v2 certificate, the PQ domain and the
    /// X-Wing public key, signed by the device key. The root never signs the X-Wing key: the
    /// chain is root → device key → X-Wing key. Not used yet (#797).
    pub fn pq_certificate(&self) -> Result<Vec<u8>, IdentityError> {
        let xwing = XWing::sk_to_pk(&self.xwing_secret()).to_bytes();
        let mut bytes = [self.certificate.public_bytes()?, PQ_DOMAIN, &xwing].concat();
        bytes.extend_from_slice(&self.signing_key.sign(&bytes).to_bytes());
        Ok(bytes)
    }

    pub fn create(name: &str) -> Result<(Zeroizing<String>, Self), IdentityError> {
        let mut entropy = Zeroizing::new([0; 32]);
        random_bytes(entropy.as_mut())?;
        let mnemonic = Mnemonic::from_entropy_in(Language::English, entropy.as_ref())
            .expect("32 bytes is valid BIP-39 entropy");
        let identity = Self::from_mnemonic(&mnemonic, name)?;
        Ok((Zeroizing::new(mnemonic.to_string()), identity))
    }

    /// Restore a person on a fresh device with a new key pair and certificate.
    pub fn add_device(words: &str, name: &str) -> Result<Self, IdentityError> {
        Self::from_mnemonic(&parse_words(words)?, name)
    }

    fn from_mnemonic(mnemonic: &Mnemonic, name: &str) -> Result<Self, IdentityError> {
        if !(1..=MAX_DEVICE_NAME_BYTES).contains(&name.len()) {
            return Err(IdentityError::InvalidDeviceName);
        }
        let (root, sync_key) = derive_keys(mnemonic);
        let mut signing_bytes = Zeroizing::new([0; 32]);
        let mut agreement_bytes = Zeroizing::new([0; 32]);
        random_bytes(signing_bytes.as_mut())?;
        random_bytes(agreement_bytes.as_mut())?;
        let signing_key = SigningKey::from_bytes(&signing_bytes);
        let agreement_key = StaticSecret::from(*agreement_bytes);

        let device_signing_key = signing_key.verifying_key();
        let device_agreement_key = AgreementPublicKey::from(&agreement_key).to_bytes();
        let created_at = unix_seconds()?;
        let mut salt = [0; 32];
        random_bytes(&mut salt)?;
        let mut public = public_certificate_payload(
            &device_signing_key,
            &device_agreement_key,
            created_at,
            &name_commitment(&salt, name),
        );
        public.extend_from_slice(&root.sign(&public).to_bytes());
        let mut certificate =
            DeviceCertificate::verify_public(root.verifying_key().to_bytes(), &public)?;
        certificate.name = name.to_owned();
        certificate.salt = Some(salt);
        Ok(Self {
            signing_key,
            agreement_key,
            sync_key,
            certificate,
        })
    }

    /// Reconstruct a stored identity and check both device keys against its certificate.
    pub fn from_key_bytes(
        signing_key: &[u8; 32],
        agreement_key: &[u8; 32],
        sync_key: &[u8; 32],
        certificate: DeviceCertificate,
    ) -> Result<Self, IdentityError> {
        let signing_key = SigningKey::from_bytes(signing_key);
        let agreement_key = StaticSecret::from(*agreement_key);
        if signing_key.verifying_key() != certificate.device_signing_key
            || AgreementPublicKey::from(&agreement_key).as_bytes()
                != &certificate.device_agreement_key
        {
            return Err(IdentityError::KeyMismatch);
        }
        Ok(Self {
            signing_key,
            agreement_key,
            sync_key: Zeroizing::new(*sync_key),
            certificate,
        })
    }
}

#[derive(Clone, Debug)]
pub struct DeviceCertificate {
    person_id: PersonId,
    device_signing_key: VerifyingKey,
    device_agreement_key: [u8; 32],
    created_at: u64,
    name: String,
    signature: Signature,
    public: Option<Vec<u8>>,
    salt: Option<[u8; 32]>,
}

impl DeviceCertificate {
    pub fn person_id(&self) -> &PersonId {
        &self.person_id
    }

    pub fn signing_key(&self) -> &VerifyingKey {
        &self.device_signing_key
    }

    pub fn agreement_key(&self) -> &[u8; 32] {
        &self.device_agreement_key
    }

    pub fn created_at(&self) -> u64 {
        self.created_at
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn public_bytes(&self) -> Result<&[u8], IdentityError> {
        self.public
            .as_deref()
            .ok_or(IdentityError::LegacyCertificate)
    }

    pub fn verify_public(person_id: PersonId, bytes: &[u8]) -> Result<Self, IdentityError> {
        if bytes.len() != PUBLIC_CERT_LEN {
            return Err(IdentityError::InvalidEncoding);
        }
        let (payload, signature) = bytes
            .split_last_chunk()
            .ok_or(IdentityError::InvalidEncoding)?;
        let fields = payload
            .strip_prefix(PUBLIC_CERT_DOMAIN)
            .ok_or(IdentityError::InvalidEncoding)?;
        let (signing, fields) = fields
            .split_first_chunk()
            .ok_or(IdentityError::InvalidEncoding)?;
        let (agreement, fields) = fields
            .split_first_chunk()
            .ok_or(IdentityError::InvalidEncoding)?;
        let (created_at, _) = fields
            .split_first_chunk()
            .ok_or(IdentityError::InvalidEncoding)?;
        let signature = Signature::from_bytes(signature);
        verify_signature(&person_id, payload, &signature)?;
        if x25519_dalek::x25519([1; 32], *agreement) == [0; 32] {
            return Err(IdentityError::InvalidPublicKey);
        }
        Ok(Self {
            person_id,
            device_signing_key: public_key(signing)?,
            device_agreement_key: *agreement,
            created_at: u64::from_be_bytes(*created_at),
            name: String::new(),
            signature,
            public: Some(bytes.to_vec()),
            salt: None,
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        if let Some(public) = &self.public {
            return match self.salt {
                Some(salt) => [LOCAL_CERT_DOMAIN, public, &salt, self.name.as_bytes()].concat(),
                None => public.clone(),
            };
        }
        let mut bytes = certificate_payload(
            &self.device_signing_key,
            &self.device_agreement_key,
            self.created_at,
            &self.name,
        );
        bytes.extend_from_slice(&self.signature.to_bytes());
        bytes
    }

    pub fn verify(person_id: PersonId, bytes: &[u8]) -> Result<Self, IdentityError> {
        if let Some(fields) = bytes.strip_prefix(LOCAL_CERT_DOMAIN) {
            let (public, opening) = fields
                .split_first_chunk::<PUBLIC_CERT_LEN>()
                .ok_or(IdentityError::InvalidEncoding)?;
            let (salt, name) = opening
                .split_first_chunk()
                .ok_or(IdentityError::InvalidEncoding)?;
            if !(1..=MAX_DEVICE_NAME_BYTES).contains(&name.len()) {
                return Err(IdentityError::InvalidEncoding);
            }
            let name = std::str::from_utf8(name).map_err(|_| IdentityError::InvalidEncoding)?;
            let mut certificate = Self::verify_public(person_id, public)?;
            if public[PUBLIC_CERT_LEN - 96..PUBLIC_CERT_LEN - 64] != name_commitment(salt, name) {
                return Err(IdentityError::InvalidSignature);
            }
            certificate.name = name.to_owned();
            certificate.salt = Some(*salt);
            return Ok(certificate);
        }
        if bytes.starts_with(PUBLIC_CERT_DOMAIN) {
            return Self::verify_public(person_id, bytes);
        }
        let (payload, signature) = bytes
            .split_last_chunk()
            .ok_or(IdentityError::InvalidEncoding)?;
        let fields = payload
            .strip_prefix(CERT_DOMAIN)
            .ok_or(IdentityError::InvalidEncoding)?;
        let (signing, fields) = fields
            .split_first_chunk()
            .ok_or(IdentityError::InvalidEncoding)?;
        let (agreement, fields) = fields
            .split_first_chunk()
            .ok_or(IdentityError::InvalidEncoding)?;
        let (created_at, fields) = fields
            .split_first_chunk()
            .ok_or(IdentityError::InvalidEncoding)?;
        let Some((&name_len, name)) = fields.split_first() else {
            return Err(IdentityError::InvalidEncoding);
        };
        if name.len() != usize::from(name_len) || !(1..=MAX_DEVICE_NAME_BYTES).contains(&name.len())
        {
            return Err(IdentityError::InvalidEncoding);
        }
        let name = std::str::from_utf8(name).map_err(|_| IdentityError::InvalidEncoding)?;
        let signature = Signature::from_bytes(signature);
        verify_signature(&person_id, payload, &signature)?;

        Ok(Self {
            person_id,
            device_signing_key: public_key(signing)?,
            device_agreement_key: *agreement,
            created_at: u64::from_be_bytes(*created_at),
            name: name.to_owned(),
            signature,
            public: None,
            salt: None,
        })
    }

    pub fn is_revoked(&self, revocations: &[Revocation]) -> bool {
        revocations.iter().any(|revocation| {
            revocation.person_id == self.person_id
                && revocation.device_signing_key == self.device_signing_key.to_bytes()
        })
    }
}

/// A v3 device certificate: a v2 certificate and the X-Wing key its device signed.
#[derive(Clone, Debug)]
pub struct PqCertificate {
    pub certificate: DeviceCertificate,
    xwing: XWingPublicKey,
}

impl PqCertificate {
    pub fn xwing_key(&self) -> &XWingPublicKey {
        &self.xwing
    }

    /// Verify a v3 certificate (`PQ_CERT_LEN` bytes). The first `PUBLIC_CERT_LEN` bytes must
    /// verify as the person's v2 certificate, and that certificate's device key must have
    /// signed everything before its signature, so a tail can't move to another certificate.
    pub fn verify(person_id: PersonId, bytes: &[u8]) -> Result<Self, IdentityError> {
        if bytes.len() != PQ_CERT_LEN {
            return Err(IdentityError::InvalidEncoding);
        }
        let (payload, signature) = bytes
            .split_last_chunk()
            .ok_or(IdentityError::InvalidEncoding)?;
        let (public, tail) = payload
            .split_first_chunk::<PUBLIC_CERT_LEN>()
            .ok_or(IdentityError::InvalidEncoding)?;
        let xwing = tail
            .strip_prefix(PQ_DOMAIN)
            .ok_or(IdentityError::InvalidEncoding)?;
        let certificate = DeviceCertificate::verify_public(person_id, public)?;
        certificate
            .device_signing_key
            .verify_strict(payload, &Signature::from_bytes(signature))
            .map_err(|_| IdentityError::InvalidSignature)?;
        // Parsing runs the FIPS 203 encapsulation key check (every coefficient below q).
        let key = XWingPublicKey::from_bytes(xwing).map_err(|_| IdentityError::InvalidPublicKey)?;
        // Like the v2 certificate's X25519 key, reject a low-order X25519 half, which would
        // leave only ML-KEM protecting wraps to this device.
        let x25519: [u8; 32] = xwing[1184..].try_into().expect("32-byte X25519 half");
        if x25519_dalek::x25519([1; 32], x25519) == [0; 32] {
            return Err(IdentityError::InvalidPublicKey);
        }
        Ok(Self {
            certificate,
            xwing: key,
        })
    }
}

/// Maximum signed device revocations retained for one person.
pub const REVOCATIONS_PER_PERSON: usize = 64;

#[derive(Debug)]
pub struct Revocation {
    person_id: PersonId,
    device_signing_key: [u8; 32],
    revoked_at: u64,
    signature: Signature,
}

impl Revocation {
    pub fn person_id(&self) -> &PersonId {
        &self.person_id
    }

    pub fn device_signing_key(&self) -> &[u8; 32] {
        &self.device_signing_key
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = revocation_payload(&self.device_signing_key, self.revoked_at);
        bytes.extend_from_slice(&self.signature.to_bytes());
        bytes
    }

    pub fn verify(person_id: PersonId, bytes: &[u8]) -> Result<Self, IdentityError> {
        let (payload, signature) = bytes
            .split_last_chunk()
            .ok_or(IdentityError::InvalidEncoding)?;
        let fields = payload
            .strip_prefix(REVOCATION_DOMAIN)
            .ok_or(IdentityError::InvalidEncoding)?;
        let (signing, time) = fields
            .split_first_chunk()
            .ok_or(IdentityError::InvalidEncoding)?;
        let time = time
            .try_into()
            .map_err(|_| IdentityError::InvalidEncoding)?;
        let signature = Signature::from_bytes(signature);
        verify_signature(&person_id, payload, &signature)?;
        public_key(signing)?;
        Ok(Self {
            person_id,
            device_signing_key: *signing,
            revoked_at: u64::from_be_bytes(time),
            signature,
        })
    }
}

pub fn revoke_device(
    words: &str,
    person: &PersonId,
    device_signing_key: [u8; 32],
) -> Result<Revocation, IdentityError> {
    public_key(&device_signing_key)?;
    let (root, _) = derive_keys(&parse_words(words)?);
    if root.verifying_key().as_bytes() != person {
        return Err(IdentityError::InvalidWords);
    }
    let revoked_at = unix_seconds()?;
    Ok(Revocation {
        person_id: *person,
        device_signing_key,
        revoked_at,
        signature: root.sign(&revocation_payload(&device_signing_key, revoked_at)),
    })
}

pub fn fingerprint(person_id: &PersonId) -> String {
    let digest = Sha256::digest(person_id);
    let [a, b, c, d, e, f, g, h] = *digest.first_chunk().expect("SHA-256 is 32 bytes");
    format!("{a:02x}{b:02x}-{c:02x}{d:02x}-{e:02x}{f:02x}-{g:02x}{h:02x}")
}

pub struct WordConfirmation([usize; 3]);

impl WordConfirmation {
    pub fn random() -> Result<Self, IdentityError> {
        let mut rng = StdRng::try_from_rng(&mut SysRng).map_err(|_| IdentityError::Randomness)?;
        let mut indices = [0; 3];
        for (slot, word_index) in indices
            .iter_mut()
            .zip(index::sample(&mut rng, WORD_COUNT, 3))
        {
            *slot = word_index;
        }
        indices.sort_unstable();
        Ok(Self(indices))
    }

    /// Zero-based positions in the recovery phrase, in ascending order.
    pub fn indices(&self) -> [usize; 3] {
        self.0
    }

    pub fn matches(&self, words: &str, answers: [&str; 3]) -> bool {
        let words = words.split_whitespace();
        words.clone().count() == WORD_COUNT
            && self.0.into_iter().zip(answers).all(|(index, answer)| {
                words
                    .clone()
                    .nth(index)
                    .is_some_and(|word| word.eq_ignore_ascii_case(answer.trim()))
            })
    }
}

fn parse_words(words: &str) -> Result<Mnemonic, IdentityError> {
    let mnemonic =
        Mnemonic::parse_in_normalized(Language::English, &Zeroizing::new(words.to_lowercase()))
            .map_err(|_| IdentityError::InvalidWords)?;
    if mnemonic.word_count() != WORD_COUNT {
        return Err(IdentityError::InvalidWords);
    }
    Ok(mnemonic)
}

fn derive_keys(mnemonic: &Mnemonic) -> (SigningKey, Zeroizing<[u8; 32]>) {
    let seed = Zeroizing::new(mnemonic.to_seed_normalized(""));
    let hkdf = Hkdf::<Sha256>::new(None, seed.as_ref());
    let mut root = Zeroizing::new([0; 32]);
    let mut sync = Zeroizing::new([0; 32]);
    hkdf.expand(b"rusttalk root v1", root.as_mut())
        .expect("32-byte HKDF output");
    hkdf.expand(b"rusttalk sync v1", sync.as_mut())
        .expect("32-byte HKDF output");
    (SigningKey::from_bytes(&root), sync)
}

pub fn random_bytes(bytes: &mut [u8]) -> Result<(), IdentityError> {
    SysRng
        .try_fill_bytes(bytes)
        .map_err(|_| IdentityError::Randomness)
}

fn unix_seconds() -> Result<u64, SystemTimeError> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

fn name_commitment(salt: &[u8; 32], name: &str) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"rusttalk-device-name-v2");
    hash.update(salt);
    hash.update(name.as_bytes());
    hash.finalize().into()
}

fn public_certificate_payload(
    signing: &VerifyingKey,
    agreement: &[u8; 32],
    created_at: u64,
    name_commitment: &[u8; 32],
) -> Vec<u8> {
    [
        PUBLIC_CERT_DOMAIN,
        signing.as_bytes(),
        agreement,
        &created_at.to_be_bytes(),
        name_commitment,
    ]
    .concat()
}

fn certificate_payload(
    signing: &VerifyingKey,
    agreement: &[u8; 32],
    created_at: u64,
    name: &str,
) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(CERT_DOMAIN.len() + 32 + 32 + 8 + 1 + name.len() + 64);
    bytes.extend_from_slice(CERT_DOMAIN);
    bytes.extend_from_slice(signing.as_bytes());
    bytes.extend_from_slice(agreement);
    bytes.extend_from_slice(&created_at.to_be_bytes());
    bytes.push(name.len() as u8);
    bytes.extend_from_slice(name.as_bytes());
    bytes
}

fn revocation_payload(signing: &[u8; 32], revoked_at: u64) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(REVOCATION_DOMAIN.len() + 32 + 8 + 64);
    bytes.extend_from_slice(REVOCATION_DOMAIN);
    bytes.extend_from_slice(signing);
    bytes.extend_from_slice(&revoked_at.to_be_bytes());
    bytes
}

fn public_key(bytes: &[u8; 32]) -> Result<VerifyingKey, IdentityError> {
    let key = VerifyingKey::from_bytes(bytes).map_err(|_| IdentityError::InvalidPublicKey)?;
    if key.is_weak() {
        return Err(IdentityError::InvalidPublicKey);
    }
    Ok(key)
}

fn verify_signature(
    person_id: &PersonId,
    payload: &[u8],
    signature: &Signature,
) -> Result<(), IdentityError> {
    public_key(person_id)?
        .verify_strict(payload, signature)
        .map_err(|_| IdentityError::InvalidSignature)
}

#[cfg(test)]
mod tests;
