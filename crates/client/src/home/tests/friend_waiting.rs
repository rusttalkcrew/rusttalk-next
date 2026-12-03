//! A friend message (#753) waits on this device until a server has it: Friends
//! says so, it goes out again when a server comes online, and a cancel replaces it.

use super::*;
use crate::{
    friends::Act,
    net::{Command, Update},
};
use egui_kittest::{Harness, kittest::Queryable};
use rusttalk_core::client::FriendSignal;

type Screen = (Home, crate::update::Updater, crate::keystore::Keystore);

/// The whole screen on Friends → Pending, with a request to Ann.
fn screen(size: Vec2, dark: bool) -> Harness<'static, Option<Screen>> {
    let (mut files, _sent) = files_harness(dark);
    let mut home = files.state_mut().take().unwrap();
    home.view = View::Direct(None);
    home.layout.list = false;
    home.friends_tab = friends::Tab::Pending;
    home.friends.act(ANN, Act::Add, "Ann", 1);
    let data = tempfile::tempdir().unwrap();
    let mut harness = Harness::builder()
        .with_size(size)
        .with_context_setup(ui::install)
        .with_theme(if dark {
            egui::Theme::Dark
        } else {
            egui::Theme::Light
        })
        .build_ui_state(
            |ui, screen: &mut Option<Screen>| {
                if let Some((home, updates, keystore)) = screen {
                    show(ui, home, updates, keystore);
                }
            },
            None,
        );
    *harness.state_mut() = Some((
        home,
        crate::update::Updater::new(data.path()),
        crate::keystore::without_keychain(data.path()),
    ));
    harness.run_steps(6);
    harness
}

fn shows(h: &Harness<'_, Option<Screen>>, label: &str) -> bool {
    h.query_all_by_label(label).next().is_some()
}

/// Server 0 confirms it has message `id` to Ann.
fn delivered(h: &mut Harness<'_, Option<Screen>>, id: Id) {
    let ctx = h.ctx.clone();
    let home = &mut h.state_mut().as_mut().unwrap().0;
    home.apply(&ctx, Update::FriendSent(ANN, id), 1.);
    h.run_steps(3);
}

fn screenshot(h: &mut Harness<'_, Option<Screen>>, name: &str, size: Vec2, dark: bool) {
    if let Ok(dir) = std::env::var("RUSTTALK_TEST_SCREENSHOTS") {
        std::fs::create_dir_all(&dir).unwrap();
        let theme = if dark { "dark" } else { "light" };
        let path = format!("{dir}/{name}-{theme}-{}x{}.png", size.x, size.y);
        h.render().unwrap().save(path).unwrap();
    }
}

const REQUEST: Id = [42; 32];

/// Waiting until one server has it, not "Request sent": another message's
/// confirmation doesn't count, the first copy that arrives does.
#[test]
fn a_request_waits_until_a_server_has_it() {
    for dark in [true, false] {
        for size in [Vec2::new(390., 844.), Vec2::new(1100., 700.)] {
            let mut h = screen(size, dark);
            assert!(shows(&h, t!("friends.sent")));
            let home = &mut h.state_mut().as_mut().unwrap().0;
            (home.friend_outbox).add(ANN, REQUEST, FriendSignal::Request, 1);
            h.run_steps(3);
            assert!(shows(&h, t!("friends.waiting")));
            assert!(!shows(&h, t!("friends.sent")));
            screenshot(&mut h, "friend-waiting", size, dark);
            delivered(&mut h, [43; 32]);
            assert!(shows(&h, t!("friends.waiting")));
            delivered(&mut h, REQUEST);
            assert!(shows(&h, t!("friends.sent")));
            assert!(!shows(&h, t!("friends.waiting")));
        }
    }
}

/// What no server took yet goes out again, with the same ID, when a server comes
/// online: after a restart, or a send that failed.
#[test]
fn a_waiting_request_is_sent_again_when_a_server_comes_online() {
    let (mut files, mut sent) = files_harness(true);
    let mut home = files.state_mut().take().unwrap();
    home.friends.act(ANN, Act::Add, "Ann", 1);
    (home.friend_outbox).add(ANN, REQUEST, FriendSignal::Request, 1);
    while sent.try_recv().is_ok() {}
    let address = home.servers[0].address.clone();
    home.servers[0].status = Status::Offline;
    home.apply(&files.ctx, Update::Status(address, Status::Online), 1.);
    let mut resent = Vec::new();
    while let Ok(command) = sent.try_recv() {
        if let Command::Send(draft) = command {
            resent.push((draft.id, draft.peer, draft.friend.map(|(signal, _)| signal)));
        }
    }
    assert_eq!(resent, [(REQUEST, Some(ANN), Some(FriendSignal::Request))]);
}

/// A cancel made while a server is offline reaches that server too, so it drops
/// the request still waiting there instead of sending it on reconnect; the
/// cancel itself waits in its place.
#[test]
fn cancelling_offline_drops_the_waiting_request_everywhere() {
    let (mut files, mut sent) = files_harness(true);
    let mut home = files.state_mut().take().unwrap();
    home.friends.act(ANN, Act::Add, "Ann", 1);
    (home.friend_outbox).add(ANN, REQUEST, FriendSignal::Request, 1);
    home.servers[0].status = Status::Offline;
    while sent.try_recv().is_ok() {}
    home.befriend(ANN, Act::Cancel, 1.);
    let mut dropped = false;
    while let Ok(command) = sent.try_recv() {
        dropped |= matches!(command, Command::DropFriend(person) if person == ANN);
    }
    assert!(dropped, "the offline server is told too");
    let waiting: Vec<_> = home.friend_outbox.entries().map(|e| e.signal()).collect();
    assert_eq!(waiting, [Some(FriendSignal::Cancel)]);
}
