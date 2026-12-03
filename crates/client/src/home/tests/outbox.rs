use super::*;
use crate::net::Update;
use egui_kittest::kittest::Queryable;
use std::path::PathBuf;

/// A message shows at once while sending, stays with Try again when sending fails,
/// and is replaced by the server's record (from the answer and the live event) once.
#[test]
fn sent_message_shows_at_once_then_fails_retries_and_is_confirmed_once() {
    for dark in [true, false] {
        for size in [Vec2::new(390., 844.), Vec2::new(1100., 700.)] {
            let (mut h, mut commands) = files_harness(dark);
            h.ctx.data_mut(|d| d.insert_temp(files_id(PROJECTS), false));
            h.set_size(size);
            let home = h.state_mut().as_mut().unwrap();
            // Records of mine carry this device's person, as the server's do.
            let me = *home.identity.certificate.person_id();
            let server = &mut home.servers[0];
            server.dir.me = me;
            server.dir.members.edit()[0].person = me;
            let address = server.address.clone();
            let chat = server.chats.get_mut(&PROJECTS).unwrap();
            chat.at_start = true;
            chat.merge(
                vec![Msg {
                    backfilled: false,
                    id: [40; 32],
                    person: ANN,
                    at: 1_700_000_000,
                    reply_to: None,
                    quoted_author: None,
                    edit_of: None,
                    body: Body::Text("Who's coming tonight?".into()),
                    files: Vec::new(),
                    live: None,
                    sticker: None,
                    replicas: Vec::new(),
                    copy_files: Vec::new(),
                }],
                false,
            );
            chat.draft = "Count me in".into();
            h.run_steps(3);
            h.get_by_label(t!("home.send")).click_accesskit();
            h.run_steps(3);
            let mut next = || {
                std::iter::from_fn(|| commands.try_recv().ok()).find_map(|cmd| match cmd {
                    Command::Send(draft) => Some(draft),
                    _ => None,
                })
            };
            let draft = next().expect("sent");
            assert_eq!(draft.text, "Count me in");
            h.get_by_label(t!("home.sending"));
            assert!(h.query_all_by_value("Count me in").next().is_some());
            let capture = |h: &mut egui_kittest::Harness<'static, Option<Home>>, phase| {
                if let Some(dir) = std::env::var_os("RUSTTALK_OUTBOX_SCREENSHOTS") {
                    std::fs::create_dir_all(&dir).unwrap();
                    let theme = if dark { "dark" } else { "light" };
                    let name = format!("{phase}-{}x{}-{theme}.png", size.x, size.y);
                    h.render()
                        .unwrap()
                        .save(PathBuf::from(dir).join(name))
                        .unwrap();
                }
            };
            capture(&mut h, "sending");

            let ctx = h.ctx.clone();
            let home = h.state_mut().as_mut().unwrap();
            home.apply(&ctx, Update::Unsent(address.clone(), draft.clone()), 1.);
            h.run_steps(3);
            h.get_by_label(t!("home.not_sent"));
            assert!(h.query_by_label(t!("home.sending")).is_none());
            assert!(h.query_all_by_value("Count me in").next().is_some());
            let chat = &h.state().as_ref().unwrap().servers[0].chats[&PROJECTS];
            assert!(
                chat.draft.is_empty(),
                "it stays in the chat, not the composer"
            );
            capture(&mut h, "failed");

            h.get_by_label(t!("common.try_again")).click_accesskit();
            h.run_steps(3);
            assert_eq!(next().expect("sent again").id, draft.id);
            h.get_by_label(t!("home.sending"));

            // The live event and the send's answer both bring the record.
            let record = Msg {
                backfilled: false,
                id: draft.id,
                person: me,
                at: 1_700_000_060,
                reply_to: None,
                quoted_author: None,
                edit_of: None,
                body: Body::Text("Count me in".into()),
                files: Vec::new(),
                live: None,
                sticker: None,
                replicas: Vec::new(),
                copy_files: Vec::new(),
            };
            let home = h.state_mut().as_mut().unwrap();
            for _ in 0..2 {
                let update = Update::Messages {
                    server: address.clone(),
                    channel: PROJECTS,
                    items: vec![record.clone()],
                    older: false,
                    page: None,
                };
                home.apply(&ctx, update, 2.);
            }
            h.run_steps(3);
            assert!(h.query_by_label(t!("home.sending")).is_none());
            assert!(h.query_by_label(t!("home.not_sent")).is_none());
            let chat = &h.state().as_ref().unwrap().servers[0].chats[&PROJECTS];
            assert!(chat.outbox.is_empty());
            let mine = chat.messages.iter().filter(|msg| msg.id == draft.id);
            assert_eq!(mine.count(), 1);
            // A late failure of the first try doesn't bring it back.
            let home = h.state_mut().as_mut().unwrap();
            home.apply(&ctx, Update::Unsent(address.clone(), draft.clone()), 3.);
            h.run_steps(3);
            assert!(h.query_by_label(t!("home.not_sent")).is_none());
            let chat = &h.state().as_ref().unwrap().servers[0].chats[&PROJECTS];
            assert!(chat.draft.is_empty());
        }
    }
}

/// A server reconnecting a moment keeps what is written: the composer still sends.
#[test]
fn a_reconnecting_server_still_takes_messages() {
    let (mut h, mut commands) = files_harness(true);
    h.ctx.data_mut(|d| d.insert_temp(files_id(PROJECTS), false));
    let ctx = h.ctx.clone();
    let home = h.state_mut().as_mut().unwrap();
    let address = home.servers[0].address.clone();
    home.apply(&ctx, Update::Status(address, Status::Reconnecting), 0.);
    let chat = home.servers[0].chats.get_mut(&PROJECTS).unwrap();
    chat.draft = "Still here".into();
    h.run_steps(3);
    h.get_by_label(t!("home.send")).click_accesskit();
    h.run_steps(3);
    let sent = std::iter::from_fn(|| commands.try_recv().ok())
        .any(|command| matches!(command, Command::Send(draft) if draft.text == "Still here"));
    assert!(sent, "it went to the server to keep");
}

/// An upload asked again after a route change holds its bar instead of dropping to 0.
#[test]
fn an_upload_asked_again_keeps_its_progress() {
    let (mut h, _commands) = files_harness(true);
    let ctx = h.ctx.clone();
    let home = h.state_mut().as_mut().unwrap();
    let address = home.servers[0].address.clone();
    let mut shown = |what: Option<(&str, f32)>| {
        let what = what.map(|(file, done)| (file.to_string(), done));
        home.apply(&ctx, Update::Uploading(address.clone(), PROJECTS, what), 0.);
        home.servers[0].chats[&PROJECTS].uploading.clone()
    };
    assert_eq!(shown(Some(("a.png", 0.6))), Some(("a.png".into(), 0.6)));
    assert_eq!(shown(Some(("a.png", 0.0))), Some(("a.png".into(), 0.6)));
    assert_eq!(shown(Some(("a.png", 0.7))), Some(("a.png".into(), 0.7)));
    assert_eq!(shown(None), None);
    // A new upload starts from its own beginning.
    assert_eq!(shown(Some(("a.png", 0.1))), Some(("a.png".into(), 0.1)));
    assert_eq!(shown(Some(("b.png", 0.0))), Some(("b.png".into(), 0.0)));
}

/// A DM uploads once per shared server into one bar: it shows the slowest copy, so it
/// doesn't drop back when the fastest is done.
#[test]
fn a_dm_upload_shows_its_slowest_copy() {
    let (mut h, _commands) = files_harness(true);
    let ctx = h.ctx.clone();
    let home = h.state_mut().as_mut().unwrap();
    let known = KnownServer {
        address: "https://second.example.org/".parse().unwrap(),
        server_id: [3; 32],
        tls_fingerprint: None,
    };
    let (commands, _sent) = tokio::sync::mpsc::unbounded_channel();
    home.servers.push(new_server(known, "Second", commands));
    let copies = [([8; 32], 0), ([9; 32], 1)];
    for (channel, index) in copies {
        let dm = crate::server::Dm { channel, peer: ANN };
        home.servers[index].dir.dms.push(dm);
    }
    let addresses: Vec<_> = (home.servers.iter()).map(|s| s.address.clone()).collect();
    let mut shown = |index: usize, done: Option<f32>| {
        let what = done.map(|done| ("a.png".to_string(), done));
        let channel = copies[index].0;
        home.apply(
            &ctx,
            Update::Uploading(addresses[index].clone(), channel, what),
            0.,
        );
        home.threads[&ANN]
            .chat
            .uploading
            .as_ref()
            .map(|(_, done)| *done)
    };
    assert_eq!(shown(0, Some(0.0)), Some(0.0));
    assert_eq!(shown(1, Some(0.0)), Some(0.0));
    assert_eq!(shown(0, Some(1.0)), Some(0.0));
    assert_eq!(shown(1, Some(0.3)), Some(0.3));
    assert_eq!(shown(0, None), Some(0.3), "the fast copy is done");
    assert_eq!(shown(1, Some(0.5)), Some(0.5));
    assert_eq!(shown(1, None), None);

    // A server left, or a draft that didn't go, shows no upload any more.
    assert_eq!(shown(0, Some(0.2)), Some(0.2));
    assert_eq!(shown(1, Some(0.4)), Some(0.2));
    home.threads.get_mut(&ANN).unwrap().forget(&addresses[0]);
    let thread = &home.threads[&ANN];
    assert_eq!(
        thread.chat.uploading.as_ref().map(|(_, done)| *done),
        Some(0.4)
    );
    let draft = crate::net::Draft {
        forum_post: false,
        id: [0; 32],
        channel: copies[1].0,
        peer: Some(ANN),
        text: String::new(),
        reply_to: None,
        edit_of: None,
        revision: 0,
        files: vec![std::path::PathBuf::from("a.png")],
        sensitive: false,
        keep: Vec::new(),
        sticker: None,
        friend: None,
        poke: false,
        poll: None,
        voice_request: None,
        preview: None,
        inline: Vec::new(),
        queued: Default::default(),
    };
    home.apply(&ctx, Update::Unsent(addresses[1].clone(), draft), 0.);
    assert!(home.threads[&ANN].chat.uploading.is_none());
}
