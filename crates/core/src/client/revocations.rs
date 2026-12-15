//! Root-signed, permanent device revocations shared by all connections in a profile.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::OsStr,
    fmt::Write,
    fs, io,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, Weak},
};

use super::sync::{Failures, Peer, Snapshot};
use crate::{
    auth::{decode, decode_bytes, encode},
    identity::{
        DeviceCertificate, DeviceIdentity, PUBLIC_CERT_LEN, PersonId, REVOCATIONS_PER_PERSON,
        Revocation,
    },
};
use anyhow::{Result, ensure};

// A server can also invent whole members with valid certificates, and change them between replies.
const MAX_PEOPLE: usize = 1024;
pub(super) const MAX_PER_REPLY: usize = 4096;
/// Most devices pinned to a PQ tail. A server can list made-up members, so the pins stop
/// growing here instead of filling the disk.
const MAX_PQ_PINS: usize = 16384;

type Changes = tokio::sync::watch::Sender<()>;
static PROFILES: LazyLock<Mutex<HashMap<PathBuf, Weak<Changes>>>> = LazyLock::new(Default::default);

fn key_filename(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn count_keys(dir: &Path) -> Result<usize> {
    let mut count = 0;
    for entry in fs::read_dir(dir)? {
        if key_filename(&entry?.file_name()) {
            count += 1;
        }
    }
    Ok(count)
}

pub(super) fn verify(person: &PersonId, encoded: &str) -> Result<Revocation> {
    ensure!(encoded.len() <= 256, "oversized device revocation");
    Ok(Revocation::verify(*person, &decode_bytes(encoded)?)?)
}

fn read_record(person: &PersonId, path: &Path) -> Result<Revocation> {
    let mut bytes = Vec::new();
    fs::File::open(path)?.take(513).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 512, "oversized saved device revocation");
    let encoded: String = serde_json::from_slice(&bytes)?;
    let record = verify(person, &encoded)?;
    ensure!(
        path.file_name() == Some(OsStr::new(&filename(record.device_signing_key()))),
        "device key differs from filename"
    );
    Ok(record)
}

#[derive(Clone)]
pub struct Revocations(PathBuf, Arc<Changes>);

// Lowercase hex also distinguishes all keys on case-insensitive filesystems.
fn filename(key: &[u8; 32]) -> String {
    let mut name = String::with_capacity(64);
    for byte in key {
        write!(name, "{byte:02x}").expect("writing to String");
    }
    name
}

impl Revocations {
    /// Wake every server connection when another connection learns a signed removal.
    pub fn changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.1.subscribe()
    }

    pub fn in_profile(data: &Path) -> Self {
        let dir = data.join("revocations");
        let mut profiles = PROFILES.lock().expect("profile revocations");
        profiles.retain(|_, sender| sender.strong_count() > 0);
        let sender = profiles
            .get(&dir)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let sender = Arc::new(Changes::default());
                profiles.insert(dir.clone(), Arc::downgrade(&sender));
                sender
            });
        Self(dir, sender)
    }

    pub(super) fn rotation_file(&self, server: &[u8; 32]) -> PathBuf {
        self.0.join("scopes").join(filename(server))
    }

    pub fn check(&self, person: &PersonId, device: &[u8; 32]) -> Result<()> {
        let file = self.0.join(filename(person)).join(filename(device));
        ensure!(!file.try_exists()?, "device revoked");
        Ok(())
    }

    pub(super) fn allows(&self, certificate: &DeviceCertificate) -> bool {
        self.check(
            certificate.person_id(),
            certificate.signing_key().as_bytes(),
        )
        .is_ok()
    }

    /// Invalid signatures have no effect, including on other records in the same reply.
    pub fn observe(&self, person: &PersonId, encoded: &str) -> Result<bool> {
        let Ok(record) = verify(person, encoded) else {
            tracing::warn!("ignored invalid device revocation");
            return Ok(false);
        };
        self.remember(&record)
    }

    /// Save a locally signed removal before device sync attempts any network delivery.
    pub fn remove_other_device(
        &self,
        current: &DeviceCertificate,
        record: &Revocation,
    ) -> Result<()> {
        ensure!(
            record.person_id() == current.person_id(),
            "wrong revocation owner"
        );
        ensure!(
            record.device_signing_key() != current.signing_key().as_bytes(),
            "cannot remove current device"
        );
        self.remember_own(record)?;
        Ok(())
    }

    pub(super) fn remember(&self, record: &Revocation) -> Result<bool> {
        self.save(record, false)
    }

    /// Other people filling the store must never stop this account removing its own devices.
    pub(super) fn remember_own(&self, record: &Revocation) -> Result<bool> {
        self.save(record, true)
    }

    fn save(&self, record: &Revocation, own: bool) -> Result<bool> {
        let dir = self.0.join(filename(record.person_id()));
        let file = dir.join(filename(record.device_signing_key()));
        if file.try_exists()? && read_record(record.person_id(), &file).is_ok() {
            return Ok(false);
        }
        fs::create_dir_all(&self.0)?;
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.0.join("store.lock"))?;
        lock.lock()?;
        if file.try_exists()? && read_record(record.person_id(), &file).is_ok() {
            return Ok(false);
        }
        if !dir.try_exists()? {
            ensure!(
                own || count_keys(&self.0)? < MAX_PEOPLE,
                "device revocation profile limit reached"
            );
            fs::create_dir(&dir)?;
        }
        ensure!(
            file.try_exists()? || count_keys(&dir)? < REVOCATIONS_PER_PERSON,
            "device revocation owner limit reached"
        );
        super::save_json(&dir, &file, &encode(&record.to_bytes()))?;
        super::keys::device_revoked();
        self.1.send_replace(());
        #[cfg(unix)]
        for path in [&dir, &self.0, self.0.parent().expect("profile directory")] {
            fs::File::open(path)?.sync_all()?;
        }
        Ok(true)
    }

    /// A damaged tombstone still blocks its key by filename. Never relay its contents.
    pub(super) fn records(&self, person: &PersonId) -> Result<Vec<Revocation>> {
        let entries = match fs::read_dir(self.0.join(filename(person))) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            result => result?,
        };
        let mut records = Vec::new();
        for entry in entries {
            let read = || -> Result<Option<Revocation>> {
                let entry = entry?;
                if !key_filename(&entry.file_name()) {
                    return Ok(None);
                }
                Ok(Some(read_record(person, &entry.path())?))
            };
            match read() {
                Ok(Some(record)) => records.push(record),
                Ok(None) => (),
                Err(_) => tracing::warn!("skipped unreadable or invalid saved device revocation"),
            }
        }
        Ok(records)
    }

    /// Merge this owner's records from every encrypted snapshot; publish new, verified records
    /// to each available server and return only verified records for the next encrypted blob.
    pub async fn relay<'a, 'p>(
        &self,
        person: &PersonId,
        snapshots: impl IntoIterator<Item = &'a Snapshot>,
        peers: &[Peer<'p>],
    ) -> Result<(BTreeSet<String>, Failures<'p>)> {
        for snapshot in snapshots {
            ensure!(
                snapshot.state.revocations.len() <= MAX_PER_REPLY,
                "oversized sync revocation list"
            );
            for encoded in &snapshot.state.revocations {
                match verify(person, encoded) {
                    Ok(record) => _ = self.remember_own(&record)?,
                    Err(_) => tracing::warn!("ignored invalid device revocation"),
                }
            }
        }
        let mut verified = BTreeSet::new();
        // A server that missed a record must be retried, or a revoked device keeps access there.
        let mut failures: Failures<'p> = Vec::new();
        for record in self.records(person)? {
            for &(server, session) in peers {
                if let Err(error) = server.publish_revocation(session, &record).await {
                    tracing::warn!(%error, "publishing device revocation failed");
                    failures.push((server, error));
                }
            }
            verified.insert(encode(&record.to_bytes()));
        }
        Ok((verified, failures))
    }

    /// PQ pins (#803) live next to the revocations, so every server in the profile shares
    /// them: `pq/<device>` holds SHA-256 of the device's PQ tail as first seen on any server
    /// or in device sync, and `pq/servers/<server>` marks a server that offered hybrid wraps.
    fn pq_dir(&self) -> PathBuf {
        self.0.join("pq")
    }

    /// The pinned hash of `device`'s PQ tail. A damaged pin still pins the device, to a
    /// hash no tail has, so it fails closed.
    pub fn pq_pin(&self, device: &[u8; 32]) -> Result<Option<[u8; 32]>> {
        let file = match fs::File::open(self.pq_dir().join(filename(device))) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        let mut bytes = Vec::new();
        file.take(128).read_to_end(&mut bytes)?;
        let hash = serde_json::from_slice::<String>(&bytes).ok();
        Ok(Some(
            hash.and_then(|hash| decode::<32>(&hash).ok())
                .unwrap_or_default(),
        ))
    }

    /// Pin each device to its tail's hash unless it already is. Pins never change or
    /// expire: a device's tail is derived from its key, so a different one is never
    /// legitimate. Returns the devices already pinned to a different hash. `own` devices, from the sync blob, may pass the limit, so
    /// other people's made-up devices can't keep this account's own from being pinned.
    pub fn pin_pq(&self, pins: &[([u8; 32], [u8; 32])], own: bool) -> Result<HashSet<[u8; 32]>> {
        let mut differ = HashSet::new();
        let mut new = Vec::new();
        for &(device, hash) in pins {
            match self.pq_pin(&device)? {
                Some(pinned) if pinned != hash => _ = differ.insert(device),
                Some(_) => {}
                None => new.push((device, hash)),
            }
        }
        if new.is_empty() {
            return Ok(differ);
        }
        let dir = self.pq_dir();
        fs::create_dir_all(&dir)?;
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.0.join("store.lock"))?;
        lock.lock()?;
        let mut room = MAX_PQ_PINS.saturating_sub(count_keys(&dir)?);
        for (device, hash) in new {
            // Another connection may have pinned it meanwhile.
            match self.pq_pin(&device)? {
                Some(pinned) if pinned != hash => _ = differ.insert(device),
                Some(_) => {}
                None if own || room > 0 => {
                    let file = dir.join(filename(&device));
                    // Unsaved, the tail is still verified: it wraps hybrid, just unpinned.
                    match super::save_json(&dir, &file, &encode(&hash)) {
                        Ok(()) => room = room.saturating_sub(1),
                        Err(error) => tracing::warn!(%error, "couldn't save a PQ pin"),
                    }
                }
                None => tracing::warn!("PQ pin limit reached; device not pinned"),
            }
        }
        Ok(differ)
    }

    /// Whether `server` ever offered hybrid wraps. One that stops is treated as stripping
    /// every tail, not as an old server.
    pub fn hybrid_seen(&self, server: &[u8; 32]) -> Result<bool> {
        Ok(self
            .pq_dir()
            .join("servers")
            .join(filename(server))
            .try_exists()?)
    }

    pub(super) fn saw_hybrid(&self, server: &[u8; 32]) -> Result<()> {
        if !self.hybrid_seen(server)? {
            let dir = self.pq_dir().join("servers");
            fs::create_dir_all(&dir)?;
            fs::write(dir.join(filename(server)), [])?;
        }
        Ok(())
    }

    /// Own devices' PQ pins travel in the encrypted sync blob, which no server can change:
    /// add this device's, drop removed devices', and pin every listed device.
    pub fn sync_pq(
        &self,
        identity: &DeviceIdentity,
        listed: &mut BTreeMap<String, String>,
    ) -> Result<()> {
        use sha2::{Digest, Sha256};
        let tail = identity.pq_certificate()?;
        let own = identity.certificate.signing_key().to_bytes();
        listed.insert(
            encode(&own),
            encode(&Sha256::digest(&tail[PUBLIC_CERT_LEN..])),
        );
        let person = identity.certificate.person_id();
        let mut pins = Vec::new();
        listed.retain(|device, hash| {
            let (Ok(device), Ok(hash)) = (decode::<32>(device), decode::<32>(hash)) else {
                return false;
            };
            let kept = self.check(person, &device).is_ok();
            if kept {
                pins.push((device, hash));
            }
            kept
        });
        ensure!(listed.len() <= MAX_PER_REPLY, "oversized sync PQ pin list");
        for device in self.pin_pq(&pins, true)? {
            tracing::warn!("a synced PQ pin differs from this device's; kept this device's");
            // Publish the pin kept, so the conflict isn't pushed again. A damaged pin
            // (all zeros) is not worth spreading.
            if let Some(pinned) = self.pq_pin(&device)?
                && pinned != [0; 32]
            {
                listed.insert(encode(&device), encode(&pinned));
            }
        }
        Ok(())
    }

    #[cfg(feature = "voice")]
    pub(super) fn voice_identities(
        &self,
        server: &[u8; 32],
    ) -> Result<std::collections::HashSet<String>> {
        let people = match fs::read_dir(&self.0) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
            result => result?,
        };
        let mut blocked = std::collections::HashSet::new();
        for person in people {
            let person = person?;
            if !key_filename(&person.file_name()) {
                continue;
            }
            for device in fs::read_dir(person.path())? {
                let name = device?.file_name();
                if !key_filename(&name) {
                    continue;
                }
                let name = name.to_str().expect("hexadecimal device key");
                let mut key = [0; 32];
                for (index, byte) in key.iter_mut().enumerate() {
                    *byte = u8::from_str_radix(&name[2 * index..2 * index + 2], 16)?;
                }
                blocked.insert(crate::auth::voice_identity(server, &key));
            }
        }
        Ok(blocked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{DeviceIdentity, revoke_device};

    #[test]
    fn removal_only_saves_a_sibling_signed_by_this_account() {
        let dir = tempfile::tempdir().unwrap();
        let records = Revocations::in_profile(dir.path());
        let (words, current) = DeviceIdentity::create("current").unwrap();
        let (foreign, signer) = DeviceIdentity::create("other").unwrap();
        let sibling = DeviceIdentity::add_device(&words, "sibling").unwrap();
        let current = current.certificate;
        let target = sibling.certificate.signing_key().to_bytes();
        for record in [
            revoke_device(&foreign, signer.certificate.person_id(), target).unwrap(),
            revoke_device(
                &words,
                current.person_id(),
                current.signing_key().to_bytes(),
            )
            .unwrap(),
        ] {
            assert!(records.remove_other_device(&current, &record).is_err());
        }
        assert!(records.records(current.person_id()).unwrap().is_empty());
        let signed = revoke_device(&words, current.person_id(), target).unwrap();
        records.remove_other_device(&current, &signed).unwrap();
        assert_eq!(
            Revocations::in_profile(dir.path())
                .records(current.person_id())
                .unwrap()[0]
                .to_bytes(),
            signed.to_bytes()
        );
    }

    #[test]
    fn corrupt_or_misfiled_records_do_not_block_other_records_or_get_relayed() {
        let dir = tempfile::tempdir().unwrap();
        let (words, cert) = DeviceIdentity::create("owner").unwrap();
        let person = cert.certificate.person_id();
        let record =
            revoke_device(&words, person, cert.certificate.signing_key().to_bytes()).unwrap();
        let records = Revocations::in_profile(dir.path());
        records.remember(&record).unwrap();
        let folder = records.0.join(filename(person));
        fs::write(folder.join(filename(&[8; 32])), "not json").unwrap();
        fs::write(
            folder.join(filename(&[9; 32])),
            serde_json::to_vec(&encode(&record.to_bytes())).unwrap(),
        )
        .unwrap();
        let loaded = records.records(person).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].to_bytes(), record.to_bytes());
        assert!(records.check(person, &[8; 32]).is_err());
    }

    #[test]
    fn full_owner_cannot_grow_the_store_or_evict_an_old_key() {
        let dir = tempfile::tempdir().unwrap();
        let (words, cert) = DeviceIdentity::create("owner").unwrap();
        let person = cert.certificate.person_id();
        let records = Revocations::in_profile(dir.path());
        let folder = records.0.join(filename(person));
        fs::create_dir_all(&folder).unwrap();
        for i in 0..REVOCATIONS_PER_PERSON {
            fs::write(folder.join(filename(&[i as u8; 32])), []).unwrap();
        }
        let record =
            revoke_device(&words, person, cert.certificate.signing_key().to_bytes()).unwrap();
        assert!(records.remember(&record).is_err());
        assert_eq!(count_keys(&folder).unwrap(), REVOCATIONS_PER_PERSON);
        assert!(records.check(person, &[0; 32]).is_err());
    }

    #[tokio::test]
    async fn relay_reports_a_server_that_missed_a_record() {
        let dir = tempfile::tempdir().unwrap();
        let (words, owner) = DeviceIdentity::create("owner").unwrap();
        let sibling = DeviceIdentity::add_device(&words, "sibling").unwrap();
        let person = owner.certificate.person_id();
        let records = Revocations::in_profile(dir.path());
        let record =
            revoke_device(&words, person, sibling.certificate.signing_key().to_bytes()).unwrap();
        records.remember(&record).unwrap();
        // Nothing serves this address, so publishing fails.
        let server = super::super::Server::for_test(2, dir.path());
        let session = crate::auth::Session {
            token: "test".into(),
            expires_at: i64::MAX,
        };
        let (verified, failures) = records
            .relay(person, [], &[(&server, &session)])
            .await
            .unwrap();
        assert_eq!(verified, [encode(&record.to_bytes())].into());
        assert_eq!(failures.len(), 1);
        assert!(std::ptr::eq(failures[0].0, &server));
    }

    #[test]
    fn own_devices_pin_each_other_through_the_sync_blob() {
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir().unwrap();
        let (words, me) = DeviceIdentity::create("me").unwrap();
        let sibling = DeviceIdentity::add_device(&words, "sibling").unwrap();
        let removed = DeviceIdentity::add_device(&words, "removed").unwrap();
        let person = me.certificate.person_id();
        let hash = |device: &DeviceIdentity| -> [u8; 32] {
            Sha256::digest(&device.pq_certificate().unwrap()[PUBLIC_CERT_LEN..]).into()
        };
        let key = |device: &DeviceIdentity| device.certificate.signing_key().to_bytes();
        let records = Revocations::in_profile(dir.path());
        records
            .remember(&crate::identity::revoke_device(&words, person, key(&removed)).unwrap())
            .unwrap();
        // The sibling's blob lists itself and the removed device.
        let mut listed: BTreeMap<_, _> = [&sibling, &removed]
            .map(|device| (encode(&key(device)), encode(&hash(device))))
            .into();
        records.sync_pq(&me, &mut listed).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[&encode(&key(&me))], encode(&hash(&me)));
        assert_eq!(
            records.pq_pin(&key(&sibling)).unwrap(),
            Some(hash(&sibling))
        );
        assert_eq!(records.pq_pin(&key(&me)).unwrap(), Some(hash(&me)));
        assert_eq!(records.pq_pin(&key(&removed)).unwrap(), None);
        // A pin never changes, also not through the blob.
        listed.insert(encode(&key(&sibling)), encode(&[7; 32]));
        records.sync_pq(&me, &mut listed).unwrap();
        assert_eq!(
            records.pq_pin(&key(&sibling)).unwrap(),
            Some(hash(&sibling))
        );
        // The blob takes the kept pin back, so the conflict isn't pushed again.
        assert_eq!(listed[&encode(&key(&sibling))], encode(&hash(&sibling)));
        assert_eq!(
            records
                .pin_pq(&[(key(&sibling), [7; 32])], false)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn made_up_devices_can_fill_the_pins_but_never_block_own_devices() {
        let dir = tempfile::tempdir().unwrap();
        let records = Revocations::in_profile(dir.path());
        let pins = records.pq_dir();
        fs::create_dir_all(&pins).unwrap();
        for i in 0..MAX_PQ_PINS {
            let mut key = [0; 32];
            key[..8].copy_from_slice(&(i as u64).to_be_bytes());
            fs::write(pins.join(filename(&key)), []).unwrap();
        }
        let (device, hash) = ([0xaa; 32], [1; 32]);
        assert!(records.pin_pq(&[(device, hash)], false).unwrap().is_empty());
        assert_eq!(records.pq_pin(&device).unwrap(), None);
        records.pin_pq(&[(device, hash)], true).unwrap();
        assert_eq!(records.pq_pin(&device).unwrap(), Some(hash));
    }

    #[test]
    fn verified_revocations_survive_replay_and_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (words, b1) = DeviceIdentity::create("B1").unwrap();
        let b2 = DeviceIdentity::add_device(&words, "B2").unwrap();
        let (other, signer) = DeviceIdentity::create("other").unwrap();
        let person = b1.certificate.person_id();
        let device = b2.certificate.signing_key().to_bytes();
        let records = Revocations::in_profile(dir.path());
        let signed = |words: &str, owner: &PersonId| {
            encode(&revoke_device(words, owner, device).unwrap().to_bytes())
        };
        assert!(
            !records
                .observe(person, &signed(&other, signer.certificate.person_id()))
                .unwrap()
        );
        assert!(records.allows(&b2.certificate));
        let valid = signed(&words, person);
        assert!(records.observe(person, &valid).unwrap());
        assert!(!records.observe(person, &valid).unwrap());
        let restarted = Revocations::in_profile(dir.path());
        let stale: crate::keys::KeyState =
            serde_json::from_str(r#"{"scopes":[],"envelopes":[],"pending":[]}"#).unwrap();
        for (owner, record) in stale.revocations {
            restarted
                .observe(&crate::auth::decode(&owner).unwrap(), &record)
                .unwrap();
        }
        assert!(restarted.allows(&b1.certificate));
        assert!(!restarted.allows(&b2.certificate));
        assert_eq!(
            encode(&restarted.records(person).unwrap()[0].to_bytes()),
            valid
        );
    }
}
