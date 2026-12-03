use super::*;

const BEN: Id = [21; 32];
const CAT: Id = [22; 32];

fn note(person: Id, at: i64) -> Msg {
    Msg {
        id: [at as u8; 32],
        person,
        at,
        body: Body::Text("hi".into()),
        backfilled: false,
        reply_to: None,
        quoted_author: None,
        edit_of: None,
        files: vec![],
        live: None,
        sticker: None,
        replicas: vec![],
        copy_files: vec![],
    }
}

#[test]
fn the_dm_with_the_newest_message_comes_first() {
    let (mut fixture, _sent) = files_harness(true);
    let mut home = fixture.state_mut().take().unwrap();
    for (index, peer) in [ANN, BEN, CAT].into_iter().enumerate() {
        home.servers[0].dir.dms.push(crate::server::Dm {
            channel: [30 + index as u8; 32],
            peer,
        });
        home.friends.accept(peer, "friend", 0);
    }
    let server = home.servers[0].address.clone();
    let shown = |home: &Home| home.dm_split().0;
    // Nothing yet: the order they were opened in.
    assert_eq!(shown(&home), [ANN, BEN, CAT]);

    home.notify.touched(&server, [31; 32], 200, [200; 32]);
    home.notify.touched(&server, [32; 32], 100, [100; 32]);
    assert_eq!(shown(&home), [BEN, CAT, ANN]);

    // A message of mine to Ann moves her up too.
    home.threads.entry(ANN).or_default().chat.messages = vec![note(ME, 300)];
    assert_eq!(shown(&home), [ANN, BEN, CAT]);

    // A new message from Cat puts her on top.
    home.notify.touched(&server, [32; 32], 400, [144; 32]);
    assert_eq!(shown(&home), [CAT, ANN, BEN]);
}

/// Records not shown in the chat never move a DM: not loaded, not live.
#[test]
fn hidden_records_dont_move_a_dm() {
    let (mut fixture, _sent) = files_harness(true);
    let mut home = fixture.state_mut().take().unwrap();
    for (index, peer) in [ANN, BEN].into_iter().enumerate() {
        home.servers[0].dir.dms.push(crate::server::Dm {
            channel: [30 + index as u8; 32],
            peer,
        });
        home.friends.accept(peer, "friend", 0);
    }
    let server = home.servers[0].address.clone();
    home.notify.touched(&server, [31; 32], 100, [100; 32]);
    home.threads.entry(ANN).or_default().chat.messages = vec![note(ANN, 50)];
    assert_eq!(home.dm_split().0, [BEN, ANN]);

    let hidden = [
        Body::Poke(String::new()),
        Body::VoiceRequest(rusttalk_core::messages::VoiceRequest::Ask([9; 32], 0)),
        Body::Unreadable,
    ];
    let mut later: Vec<Msg> = (hidden.into_iter().enumerate())
        .map(|(n, body)| Msg {
            body,
            ..note(ANN, 200 + n as i64)
        })
        .collect();
    later.push(Msg {
        edit_of: Some([50; 32]),
        ..note(ANN, 210)
    });
    let messages = &mut home.threads.get_mut(&ANN).unwrap().chat.messages;
    messages.extend(later);
    assert_eq!(home.dm_split().0, [BEN, ANN]);

    // A poke I send, live: `arrived` knows me by my certificate.
    let me = *home.identity.certificate.person_id();
    let ctx = egui::Context::default();
    let poke = Msg {
        body: Body::Poke("hey".into()),
        ..note(me, 300)
    };
    home.apply(&ctx, Update::Arrived(server.clone(), [30; 32], poke), 0.0);
    assert_eq!(home.dm_split().0, [BEN, ANN]);
    // A text does move it, and mine never makes the DM unread.
    home.apply(
        &ctx,
        Update::Arrived(server.clone(), [30; 32], note(me, 301)),
        0.0,
    );
    assert_eq!(home.dm_split().0, [ANN, BEN]);
    assert!(!home.notify.unread(&server, &[30; 32]));
    assert_eq!(home.notify.mentions(&server, &[30; 32]), 0);
}

/// egui clicks a row on the frame the button is let go, so the order holds then too.
#[test]
fn the_order_holds_through_the_frame_a_click_lands() {
    let mut h = egui_kittest::Harness::builder().build_ui_state(
        |ui, (peers, shown): &mut (Vec<Id>, Vec<Id>)| {
            let mut order = peers.clone();
            hold_order(ui, "test order", &mut order);
            *shown = order;
        },
        (vec![ANN, BEN], Vec::new()),
    );
    h.run_steps(2);
    let at = egui::pos2(5.0, 5.0);
    let button = |pressed| egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Default::default(),
    };
    // Kittest runs a frame per event.
    h.event(egui::Event::PointerMoved(at));
    h.step();
    h.event(button(true));
    // A message from Ben comes in while the button is down.
    h.state_mut().0 = vec![BEN, ANN];
    h.step();
    assert_eq!(h.state().1, [ANN, BEN]);
    h.event(button(false));
    h.step();
    assert_eq!(h.state().1, [ANN, BEN]);
    h.step();
    assert_eq!(h.state().1, [BEN, ANN]);
}

#[test]
fn a_held_click_keeps_the_order_it_started_with() {
    let mut peers = [CAT, ANN, BEN, ME];
    keep_order(&[ANN, BEN, CAT], &mut peers);
    assert_eq!(peers, [ANN, BEN, CAT, ME]);
}

#[test]
fn my_newest_message_at_startup_ranks_the_dm() {
    let (mut fixture, _sent) = files_harness(true);
    let mut home = fixture.state_mut().take().unwrap();
    for (index, peer) in [ANN, BEN].into_iter().enumerate() {
        home.servers[0].dir.dms.push(crate::server::Dm {
            channel: [30 + index as u8; 32],
            peer,
        });
        home.friends.accept(peer, "friend", 0);
    }
    let server = home.servers[0].address.clone();
    let ctx = egui::Context::default();
    // Ben wrote at 100; my unanswered message to Ann at 200 was the newest in hers.
    let found = vec![
        ([31; 32], 100, [100; 32], false),
        ([30; 32], 200, [200; 32], true),
    ];
    home.apply(&ctx, Update::Latest(server.clone(), found), 0.0);
    assert_eq!(home.dm_split().0, [ANN, BEN]);
    // Mine never counts as unread.
    assert_eq!(home.notify.activity[&(server, [30; 32])].latest, 0);
}

/// Ann, Ben and Cat with a DM each on the first server, friends, Ann's newest.
fn three_dms() -> (Home, url::Url) {
    let (mut fixture, _sent) = files_harness(true);
    let mut home = fixture.state_mut().take().unwrap();
    for (index, peer) in [ANN, BEN, CAT].into_iter().enumerate() {
        home.servers[0].dir.dms.push(crate::server::Dm {
            channel: [30 + index as u8; 32],
            peer,
        });
        home.friends.accept(peer, "friend", 0);
    }
    let server = home.servers[0].address.clone();
    for (channel, at) in [([30; 32], 300), ([31; 32], 200), ([32; 32], 100)] {
        home.notify.touched(&server, channel, at, [at as u8; 32]);
    }
    (home, server)
}

/// The newest message going away brings its DM down to the one before it.
#[test]
fn deleting_the_newest_message_moves_the_dm_down() {
    let (mut home, server) = three_dms();
    let me = *home.identity.certificate.person_id();
    let pair = crate::dm::Pair {
        me,
        peer: ANN,
        deleted: &Default::default(),
    };
    let thread = home.threads.entry(ANN).or_default();
    let messages = vec![note(ANN, 50), note(me, 300)];
    thread.add(&server, [30; 32], messages, false, Some(true), &pair);
    assert_eq!(home.dm_split().0, [ANN, BEN, CAT]);

    // Deleted on the server: Ann's newest is 50 now.
    let ctx = egui::Context::default();
    let gone = Update::Deleted(server.clone(), [30; 32], [300u16 as u8; 32]);
    home.apply(&ctx, gone, 0.0);
    assert_eq!(home.dm_split().0, [BEN, CAT, ANN]);

    // A message not loaded here that was Ben's newest: nothing else is known, so Ben
    // goes down until more comes.
    home.apply(&ctx, Update::Deleted(server, [31; 32], [200; 32]), 0.0);
    assert_eq!(home.dm_split().0, [CAT, ANN, BEN]);
}

/// A row is clicked by who it is, not where it is: a row going away between press and
/// release doesn't open the DM that moved under the pointer.
#[test]
fn a_row_removed_mid_click_opens_no_other_dm() {
    let (home, _) = three_dms();
    let mut h = egui_kittest::Harness::builder()
        .with_size(Vec2::new(1100., 700.))
        .with_context_setup(ui::install)
        .build_ui_state(
            |ui, home: &mut Home| {
                Panel::left("channels")
                    .resizable(false)
                    .exact_size(layout::CHANNELS_WIDTH)
                    .show(ui, |ui| dm_list(ui, home));
            },
            home,
        );
    h.run_steps(3);
    let row = |h: &egui_kittest::Harness<'_, Home>, name: &str| {
        use egui_kittest::kittest::Queryable;
        h.get_by_role_and_label(Role::Button, name).rect().center()
    };
    let names: Vec<String> = [ANN, BEN, CAT]
        .iter()
        .map(|p| h.state().peer_name(p))
        .collect();
    let at = row(&h, &names[1]);
    let button = |pressed| egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Default::default(),
    };
    h.event(egui::Event::PointerMoved(at));
    h.step();
    h.event(button(true));
    h.step();
    // Ann's DM goes away (a synced block, say) while the button is down.
    h.state_mut().servers[0].dir.dms.retain(|dm| dm.peer != ANN);
    h.step();
    h.event(button(false));
    h.step();
    h.run_steps(2);
    // Cat's row is under the pointer now, but the press was on Ben's.
    assert!(h.state().view != View::Direct(Some(CAT)));
}
