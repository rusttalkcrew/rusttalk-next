use super::*;

#[test]
fn envelopes_bind_context_and_both_devices() {
    let (_, sender) = DeviceIdentity::create("Sender").unwrap();
    let (_, recipient) = DeviceIdentity::create("Recipient").unwrap();
    let (_, other) = DeviceIdentity::create("Other").unwrap();
    let scope = Scope {
        kind: Kind::Channel,
        id: [4; 32],
    };
    let key = random_key().unwrap();
    let context = EnvelopeContext::new([3; 32], scope, 1, &key);
    let bytes = context.wrap(&key, &recipient.certificate, &sender).unwrap();
    let open = |context: EnvelopeContext, bytes: &[u8]| {
        context.unwrap(&recipient, &sender.certificate, bytes)
    };
    assert!(open(context, &bytes).unwrap() == key);
    assert!(context.unwrap(&other, &sender.certificate, &bytes).is_err());
    assert!(
        context
            .unwrap(&recipient, &other.certificate, &bytes)
            .is_err()
    );
    assert!(
        open(
            EnvelopeContext {
                commitment: [0; 32],
                ..context
            },
            &bytes
        )
        .is_err()
    );
    let mut wrong_agreement = DeviceIdentity::from_key_bytes(
        recipient.signing_key.as_bytes(),
        recipient.agreement_key.as_bytes(),
        &recipient.sync_key,
        DeviceCertificate::verify_public(
            *recipient.certificate.person_id(),
            recipient.certificate.public_bytes().unwrap(),
        )
        .unwrap(),
    )
    .unwrap();
    wrong_agreement.agreement_key = other.agreement_key;
    assert!(matches!(
        context.unwrap(&wrong_agreement, &sender.certificate, &bytes),
        Err(KeyError::Authentication)
    ));
    for other in [
        EnvelopeContext {
            epoch: 2,
            ..context
        },
        EnvelopeContext {
            server_id: [5; 32],
            ..context
        },
        EnvelopeContext {
            scope: Scope {
                id: [5; 32],
                ..scope
            },
            ..context
        },
        EnvelopeContext {
            scope: Scope {
                kind: Kind::Space,
                ..scope
            },
            ..context
        },
    ] {
        let mut resigned = bytes[..80].to_vec();
        let info = other.info(recipient.certificate.signing_key().as_bytes());
        resigned.extend_from_slice(
            &sender
                .signing_key
                .sign(&[&info[..], &context.commitment, &resigned].concat())
                .to_bytes(),
        );
        assert!(open(other, &bytes).is_err());
        assert!(matches!(
            open(other, &resigned),
            Err(KeyError::Authentication)
        ));
    }
    for index in [32, 143] {
        let mut tampered = bytes.clone();
        tampered[index] ^= 1;
        assert!(
            context
                .verify(
                    wrong_agreement.certificate.signing_key().as_bytes(),
                    &sender.certificate,
                    &tampered
                )
                .is_err()
        );
    }
    assert!(
        context
            .verify(
                wrong_agreement.certificate.signing_key().as_bytes(),
                &sender.certificate,
                &bytes[..143]
            )
            .is_err()
    );
    let mut oversized = bytes;
    oversized.push(0);
    assert!(
        context
            .verify(
                wrong_agreement.certificate.signing_key().as_bytes(),
                &sender.certificate,
                &oversized
            )
            .is_err()
    );
}

#[test]
fn signed_envelope_must_open_to_the_committed_key() {
    let (_, device) = DeviceIdentity::create("Device").unwrap();
    let server = [3; 32];
    let scope = Scope {
        kind: Kind::Channel,
        id: [4; 32],
    };
    let context = EnvelopeContext::new(server, scope, 1, &Key::new([5; 32]));
    let wrong = Key::new([6; 32]);
    let bytes = context.wrap(&wrong, &device.certificate, &device).unwrap();
    assert!(
        context
            .verify(
                device.certificate.signing_key().as_bytes(),
                &device.certificate,
                &bytes
            )
            .is_ok()
    );
    assert!(matches!(
        context.unwrap(&device, &device.certificate, &bytes),
        Err(KeyError::Commitment)
    ));
}

#[test]
fn metadata_binds_object_epoch_and_key() {
    let key = random_key().unwrap();
    let id = b"channel";
    let server = [3; 32];
    let kind = Metadata::ChannelName;
    let mut ct = kind.seal(&server, id, 1, &key, b"secret").unwrap();
    assert_eq!(kind.open(&server, id, &key, &ct).unwrap(), b"secret");
    assert!(kind.open(&[4; 32], id, &key, &ct).is_err());
    assert!(kind.open(&server, b"other", &key, &ct).is_err());
    assert!(Metadata::ChannelTopic.open(&server, id, &key, &ct).is_err());
    assert!(kind.open(&server, id, &random_key().unwrap(), &ct).is_err());
    ct[7] = 2;
    assert!(kind.open(&server, id, &key, &ct).is_err());
    ct[7] = 1;
    ct[40] ^= 1;
    assert!(kind.open(&server, id, &key, &ct).is_err());
    assert!(
        kind.seal(&server, id, 1, &key, &[0; SMALL_METADATA + 1])
            .is_err()
    );
    assert!(kind.open(&server, id, &key, &ct[..39]).is_err());
}

#[test]
fn invite_key_binds_server_and_hides_epoch() {
    let space = random_key().unwrap();
    let link = random_key().unwrap();
    let server = [3; 32];
    let ct = seal_invite(&server, 2, &space, &link).unwrap();
    assert!(open_invite(&server, &link, &ct).unwrap() == (2, space));
    assert!(open_invite(&[4; 32], &link, &ct).is_err());
    assert!(open_invite(&server, &random_key().unwrap(), &ct).is_err());
    assert!(open_invite(&server, &link, &ct[..INVITE_BYTES - 1]).is_err());
}

#[test]
fn image_plaintext_limit_matches_ciphertext_limit() {
    let key = random_key().unwrap();
    let largest = vec![7; IMAGE_PLAINTEXT];
    let ct = Metadata::Avatar
        .seal(&[1; 32], b"person", 1, &key, &largest)
        .unwrap();
    assert_eq!(ct.len(), IMAGE_CIPHERTEXT);
    assert!(
        Metadata::Avatar
            .seal(&[1; 32], b"person", 1, &key, &[7; IMAGE_PLAINTEXT + 1])
            .is_err()
    );
}

#[test]
fn dropping_an_exclusion_or_changing_the_dm_pair_invalidates_the_commitment() {
    let key = random_key().unwrap();
    let scope = Scope {
        kind: Kind::Channel,
        id: [3; 32],
    };
    let excluded = Excluded::from([
        exclusion_id(&[9; 32], &[4; 32]),
        exclusion_id(&[9; 32], &[5; 32]),
    ]);
    let plain = EnvelopeContext::new([1; 32], scope, 2, &key);
    let dm = EnvelopeContext::new_dm([1; 32], scope, 2, &key, [[6; 32], [7; 32]]);
    let bound = dm.excluding(&excluded);
    assert_eq!(
        plain.excluding(&Default::default()).commitment,
        plain.commitment
    );
    assert_ne!(bound.commitment, plain.excluding(&excluded).commitment);
    assert_ne!(
        bound.commitment,
        dm.excluding(&Excluded::from([exclusion_id(&[9; 32], &[4; 32])]))
            .commitment
    );
    let (words, sender) = DeviceIdentity::create("sender").unwrap();
    let receiver = DeviceIdentity::add_device(&words, "receiver").unwrap();
    let wrap = bound.wrap(&key, &receiver.certificate, &sender).unwrap();
    assert!(dm.open(&receiver, &sender.certificate, &wrap).is_err());
    assert!(bound.open(&receiver, &sender.certificate, &wrap).unwrap() == key);
}

#[test]
fn voice_notices_parse_with_and_without_a_roster() {
    let roster = |json: &str| match serde_json::from_str(json).unwrap() {
        Event::VoiceChanged {
            channel,
            people,
            unknown,
        } => (channel, people, unknown),
        _ => panic!("not a voice notice"),
    };
    // From an older server: the client asks for the roster.
    let old = r#"{"type":"voice_changed","channel":"c"}"#;
    assert_eq!(roster(old), ("c".into(), None, None));
    let new = r#"{"type":"voice_changed","channel":"c","people":["p"],"unknown":2}"#;
    assert_eq!(roster(new), ("c".into(), Some(vec!["p".into()]), Some(2)));
    // Without a roster the notice keeps the older shape.
    let bare = Event::VoiceChanged {
        channel: "c".into(),
        people: None,
        unknown: None,
    };
    assert_eq!(serde_json::to_string(&bare).unwrap(), old);
}

#[test]
fn message_created_events_with_and_without_a_record_parse() {
    // From servers up to v0.3.0, and for records too large to send inline.
    let old: Event =
        serde_json::from_str(r#"{"type":"message_created","channel":"c","id":"m"}"#).unwrap();
    assert!(matches!(old, Event::MessageCreated { record: None, .. }));
    let record = crate::messages::MessageRecord {
        backfilled: false,
        id: [1; 32],
        epoch: 2,
        person: [3; 32],
        sender_device: [4; 32],
        at: 5,
        size: 6,
        envelope: "sealed".into(),
    };
    let json = serde_json::to_string(&Event::MessageCreated {
        channel: "c".into(),
        id: "m".into(),
        record: Some(Box::new(record)),
    })
    .unwrap();
    let Event::MessageCreated {
        record: Some(back), ..
    } = serde_json::from_str(&json).unwrap()
    else {
        panic!("record lost: {json}");
    };
    assert!(back.id == [1; 32] && back.envelope == "sealed");
    // Clients up to v0.3.0 know only `channel` and `id` and skip the rest.
    #[derive(serde::Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum Old {
        MessageCreated { channel: String, id: String },
    }
    let Old::MessageCreated { channel, id } = serde_json::from_str(&json).unwrap();
    assert!(channel == "c" && id == "m");
}

#[test]
fn profile_and_part_notices_stay_readable_by_older_apps() {
    // The two variants as apps before `profile` and `part` read them.
    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    #[allow(dead_code)]
    enum Old {
        MemberChanged {
            person: String,
            device: Option<String>,
        },
        ChannelChanged,
    }
    let profile = Event::MemberChanged {
        person: "p".into(),
        device: None,
        profile: Some(Box::new(MemberProfile {
            display_name_ct: Some("ct".into()),
            avatar_hash: None,
            bio_ct: None,
            status_ct: None,
            local_time_ct: None,
            banner_ct: None,
            banner_picture_hash: None,
            guestbook: None,
            hide_offline: true,
            avatar_initialized: true,
            voice_muted: false,
            timeout_until: None,
        })),
    };
    let part = Event::ChannelChanged {
        part: Some(Part::Emoji),
    };
    for event in [&profile, &part] {
        let json = serde_json::to_string(event).unwrap();
        assert!(serde_json::from_str::<Old>(&json).is_ok(), "{json}");
        assert!(event.keeps_access());
    }
    // Without the new fields the wire format is unchanged.
    let plain = Event::ChannelChanged { part: None };
    assert_eq!(
        serde_json::to_string(&plain).unwrap(),
        r#"{"type":"channel_changed"}"#
    );
    assert!(!plain.keeps_access());
    let member: Event =
        serde_json::from_str(r#"{"type":"member_changed","person":"p","device":null}"#).unwrap();
    assert!(!member.keeps_access());
    // A part from a newer server reloads everything.
    let newer: Event =
        serde_json::from_str(r#"{"type":"channel_changed","part":"stars"}"#).unwrap();
    assert!(matches!(
        newer,
        Event::ChannelChanged {
            part: Some(Part::Other)
        }
    ));
    assert!(!newer.keeps_access());
}

fn pq(device: &DeviceIdentity) -> PqCertificate {
    PqCertificate::verify(
        *device.certificate.person_id(),
        &device.pq_certificate().unwrap(),
    )
    .unwrap()
}

/// Sign `sealed` as `sender` would for `context`, under `info`.
fn signed(
    sender: &DeviceIdentity,
    info: &[u8],
    context: &EnvelopeContext,
    sealed: &[u8],
) -> Vec<u8> {
    let signature = sender
        .signing_key
        .sign(&[info, &context.commitment, sealed].concat());
    [sealed, &signature.to_bytes()].concat()
}

#[test]
fn hybrid_envelopes_bind_context_and_both_devices() {
    let (_, sender) = DeviceIdentity::create("Sender").unwrap();
    let (_, recipient) = DeviceIdentity::create("Recipient").unwrap();
    let (_, other) = DeviceIdentity::create("Other").unwrap();
    let scope = Scope {
        kind: Kind::Channel,
        id: [4; 32],
    };
    let key = random_key().unwrap();
    let context = EnvelopeContext::new([3; 32], scope, 1, &key);
    let bytes = context.wrap_hybrid(&key, &pq(&recipient), &sender).unwrap();
    assert_eq!(bytes.len(), HYBRID_ENVELOPE_LEN);
    assert_eq!(HYBRID_ENVELOPE_LEN, 1233);
    assert_eq!(bytes[0], 0x02);
    let open = |context: EnvelopeContext, bytes: &[u8]| {
        context.unwrap(&recipient, &sender.certificate, bytes)
    };
    assert!(open(context, &bytes).unwrap() == key);
    let device = recipient.certificate.signing_key().as_bytes();
    let sealed = &bytes[..HYBRID_ENVELOPE_LEN - 64];

    // Another device, or the wrong sender, fails the signature.
    assert!(matches!(
        context.unwrap(&other, &sender.certificate, &bytes),
        Err(KeyError::Signature)
    ));
    assert!(matches!(
        context.unwrap(&recipient, &other.certificate, &bytes),
        Err(KeyError::Signature)
    ));
    // The right certificate but another device's seed derives the wrong X-Wing secret.
    let wrong_seed = DeviceIdentity {
        signing_key: other.signing_key.clone(),
        agreement_key: recipient.agreement_key.clone(),
        sync_key: recipient.sync_key.clone(),
        certificate: recipient.certificate.clone(),
    };
    assert!(matches!(
        context.unwrap(&wrong_seed, &sender.certificate, &bytes),
        Err(KeyError::Authentication)
    ));

    // A flipped bit in the enc, the ciphertext or the signature fails the signature, and
    // the same change signed again still fails to decrypt.
    for index in [1, 600, XWING_ENC, 1 + XWING_ENC, HYBRID_ENVELOPE_LEN - 65] {
        let mut tampered = bytes.clone();
        tampered[index] ^= 1;
        assert!(matches!(open(context, &tampered), Err(KeyError::Signature)));
        let resigned = signed(
            &sender,
            &context.hybrid_info(device),
            &context,
            &tampered[..HYBRID_ENVELOPE_LEN - 64],
        );
        assert!(matches!(
            open(context, &resigned),
            Err(KeyError::Authentication)
        ));
    }
    for index in [HYBRID_ENVELOPE_LEN - 64, HYBRID_ENVELOPE_LEN - 1] {
        let mut tampered = bytes.clone();
        tampered[index] ^= 1;
        assert!(matches!(open(context, &tampered), Err(KeyError::Signature)));
    }

    // Signed under the classic domain, or with a wrong commitment, it doesn't verify.
    let classic_domain = signed(&sender, &context.info(device), &context, sealed);
    assert!(matches!(
        open(context, &classic_domain),
        Err(KeyError::Signature)
    ));
    assert!(
        open(
            EnvelopeContext {
                commitment: [0; 32],
                ..context
            },
            &bytes
        )
        .is_err()
    );

    // Another server, scope, kind or epoch fails the signature, and once signed for that
    // context the HPKE info no longer matches.
    for other in [
        EnvelopeContext {
            epoch: 2,
            ..context
        },
        EnvelopeContext {
            server_id: [5; 32],
            ..context
        },
        EnvelopeContext {
            scope: Scope {
                id: [5; 32],
                ..scope
            },
            ..context
        },
        EnvelopeContext {
            scope: Scope {
                kind: Kind::Space,
                ..scope
            },
            ..context
        },
    ] {
        assert!(matches!(open(other, &bytes), Err(KeyError::Signature)));
        let resigned = signed(&sender, &other.hybrid_info(device), &context, sealed);
        assert!(matches!(
            open(other, &resigned),
            Err(KeyError::Authentication)
        ));
    }
}

#[test]
fn classic_and_hybrid_envelopes_are_told_apart_by_length_and_version() {
    let (_, sender) = DeviceIdentity::create("Sender").unwrap();
    let (_, recipient) = DeviceIdentity::create("Recipient").unwrap();
    let key = random_key().unwrap();
    let context = EnvelopeContext::new(
        [3; 32],
        Scope {
            kind: Kind::Space,
            id: [4; 32],
        },
        1,
        &key,
    );
    let open = |bytes: &[u8]| context.unwrap(&recipient, &sender.certificate, bytes);
    let classic = context.wrap(&key, &recipient.certificate, &sender).unwrap();
    let hybrid = context.wrap_hybrid(&key, &pq(&recipient), &sender).unwrap();
    // Classic envelopes keep their 144-byte format and still open.
    assert_eq!(classic.len(), CLASSIC_ENVELOPE_LEN);
    assert_eq!(CLASSIC_ENVELOPE_LEN, 144);
    assert!(open(&classic).unwrap() == key);
    assert!(open(&hybrid).unwrap() == key);

    // At hybrid length, any other version byte is rejected before any signature check. A
    // hybrid cut to classic length, or a classic padded to hybrid length, is read as the
    // other format and fails that format's signature.
    for version in [0x00, 0x01, 0x03, 0xff] {
        let mut wrong = hybrid.clone();
        wrong[0] = version;
        assert!(matches!(open(&wrong), Err(KeyError::Encoding)));
    }
    let mut padded = vec![0x02];
    padded.extend_from_slice(&classic);
    padded.resize(HYBRID_ENVELOPE_LEN, 0);
    assert!(matches!(open(&padded), Err(KeyError::Signature)));
    assert!(matches!(
        open(&hybrid[..CLASSIC_ENVELOPE_LEN]),
        Err(KeyError::Signature)
    ));
    for len in [0, 1, CLASSIC_ENVELOPE_LEN + 1, HYBRID_ENVELOPE_LEN - 1] {
        assert!(matches!(open(&hybrid[..len]), Err(KeyError::Encoding)));
    }
    let mut oversized = hybrid;
    oversized.push(0);
    assert!(matches!(open(&oversized), Err(KeyError::Encoding)));
}

#[test]
fn hybrid_dm_envelopes_check_the_dm_commitment() {
    let key = random_key().unwrap();
    let scope = Scope {
        kind: Kind::Channel,
        id: [3; 32],
    };
    let dm = EnvelopeContext::new_dm([1; 32], scope, 2, &key, [[6; 32], [7; 32]]);
    let (words, sender) = DeviceIdentity::create("sender").unwrap();
    let receiver = DeviceIdentity::add_device(&words, "receiver").unwrap();
    let wrap = dm.wrap_hybrid(&key, &pq(&receiver), &sender).unwrap();
    let opened = dm.open(&receiver, &sender.certificate, &wrap).unwrap();
    assert!(opened == key);
    assert!(dm.commits_dm(&opened, [[6; 32], [7; 32]]));
    assert!(matches!(
        dm.unwrap(&receiver, &sender.certificate, &wrap),
        Err(KeyError::Commitment)
    ));
}

/// The draft-ietf-hpke-pq known-answer vector for X-Wing with HKDF-SHA256 and
/// ChaCha20-Poly1305: the suite hybrid envelopes use, opened the way `open` opens them.
#[test]
fn xwing_matches_the_known_answer_vector() {
    let vector: serde_json::Value = serde_json::from_str(include_str!("xwing_kat.json")).unwrap();
    let hex = |field: &str| -> Vec<u8> {
        let text = vector[field].as_str().unwrap();
        (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap())
            .collect()
    };
    // The 32-byte secret key is the X-Wing seed, as `xwing_secret` uses it.
    let secret = <XWing as Kem>::PrivateKey::from_bytes(&hex("skRm")).unwrap();
    assert_eq!(XWing::sk_to_pk(&secret).to_bytes().as_slice(), hex("pkRm"));
    assert_eq!(hex("pkRm").len(), crate::identity::XWING_PUBLIC_LEN);
    assert_eq!(hex("enc").len(), XWING_ENC);
    let enc = <XWing as Kem>::EncappedKey::from_bytes(&hex("enc")).unwrap();
    let plaintext = single_shot_open::<ChaCha20Poly1305, HkdfSha256, XWing>(
        &OpModeR::Base,
        &secret,
        &enc,
        &hex("info"),
        &hex("ct"),
        &hex("aad"),
    )
    .unwrap();
    assert_eq!(plaintext, hex("pt"));
}

#[test]
fn a_classic_envelope_starting_with_0x02_is_still_classic() {
    let (_, sender) = DeviceIdentity::create("Sender").unwrap();
    let (_, recipient) = DeviceIdentity::create("Recipient").unwrap();
    let key = random_key().unwrap();
    let context = EnvelopeContext::new(
        [3; 32],
        Scope {
            kind: Kind::Channel,
            id: [4; 32],
        },
        1,
        &key,
    );
    // The classic enc is random, so about one wrap in 256 starts with 0x02.
    let classic = (0..4096)
        .map(|_| context.wrap(&key, &recipient.certificate, &sender).unwrap())
        .find(|bytes| bytes[0] == 0x02)
        .unwrap();
    assert_eq!(classic.len(), CLASSIC_ENVELOPE_LEN);
    assert!(
        context
            .unwrap(&recipient, &sender.certificate, &classic)
            .unwrap()
            == key
    );
}

#[test]
fn hybrid_envelopes_need_a_positive_epoch() {
    let (_, sender) = DeviceIdentity::create("Sender").unwrap();
    let (_, recipient) = DeviceIdentity::create("Recipient").unwrap();
    let key = random_key().unwrap();
    let scope = Scope {
        kind: Kind::Channel,
        id: [4; 32],
    };
    let context = EnvelopeContext::new([3; 32], scope, 1, &key);
    let bytes = context.wrap_hybrid(&key, &pq(&recipient), &sender).unwrap();
    let device = recipient.certificate.signing_key().as_bytes();
    for epoch in [0, -1, i64::MIN] {
        let context = EnvelopeContext::new([3; 32], scope, epoch, &key);
        assert!(matches!(
            context.wrap_hybrid(&key, &pq(&recipient), &sender),
            Err(KeyError::Encoding)
        ));
        // Signed for this epoch, it is still refused before the signature is checked.
        let sealed = &bytes[..HYBRID_ENVELOPE_LEN - 64];
        let resigned = signed(&sender, &context.hybrid_info(device), &context, sealed);
        assert!(matches!(
            context.verify(device, &sender.certificate, &resigned),
            Err(KeyError::Encoding)
        ));
        assert!(matches!(
            context.open(&recipient, &sender.certificate, &resigned),
            Err(KeyError::Encoding)
        ));
    }
}

#[test]
fn hybrid_envelopes_commit_to_their_exclusions() {
    let key = random_key().unwrap();
    let scope = Scope {
        kind: Kind::Space,
        id: [3; 32],
    };
    let plain = EnvelopeContext::new([1; 32], scope, 2, &key);
    let bound = plain.excluding(&Excluded::from([exclusion_id(&[9; 32], &[4; 32])]));
    let (words, sender) = DeviceIdentity::create("sender").unwrap();
    let receiver = DeviceIdentity::add_device(&words, "receiver").unwrap();
    let wrap = bound.wrap_hybrid(&key, &pq(&receiver), &sender).unwrap();
    assert!(bound.open(&receiver, &sender.certificate, &wrap).unwrap() == key);
    // Dropping the exclusion changes the signed commitment.
    assert!(matches!(
        plain.open(&receiver, &sender.certificate, &wrap),
        Err(KeyError::Signature)
    ));
}
