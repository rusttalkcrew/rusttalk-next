//! A message that mentions you is a padded card, clear of its neighbours, with the
//! avatar where every other message has it (#812).

use super::*;
use egui_kittest::kittest::Queryable;

const STAR: Id = [8; 32];

const PLAIN: &str = "New build went through CI";
const PINGED: &str = "fyi might need to update your server. I just released 0.9.0";
const SECOND: &str = "Some nice fixes";
const AFTER: &str = "thanks, updating now";

fn text(id: u8, person: Id, at: i64, text: &str) -> Msg {
    Msg {
        backfilled: false,
        id: [id; 32],
        person,
        at,
        reply_to: None,
        quoted_author: None,
        edit_of: None,
        body: Body::Text(text.into()),
        files: Vec::new(),
        live: None,
        sticker: None,
        replicas: Vec::new(),
        copy_files: Vec::new(),
    }
}

fn token(person: Id) -> String {
    format!("<@{}>", rusttalk_core::auth::encode(&person))
}

fn harness(dark: bool, size: Vec2) -> egui_kittest::Harness<'static, Option<Home>> {
    let (mut h, _sent) = files_harness(dark);
    h.ctx.data_mut(|d| d.insert_temp(files_id(PROJECTS), false));
    h.set_size(size);
    let server = &mut h.state_mut().as_mut().unwrap().servers[0];
    let mut members = server.dir.members.to_vec();
    let mut member = members[1].clone();
    member.person = STAR;
    member.name = Some("StarDebris".into());
    members.push(member);
    server.dir.members = members.into();
    let chat = server.chats.get_mut(&PROJECTS).unwrap();
    chat.at_start = true;
    chat.merge(
        vec![
            text(1, ANN, 1_700_000_000, PLAIN),
            text(
                2,
                STAR,
                1_700_000_100,
                &format!("{} {PINGED}\n{SECOND}", token(ME)),
            ),
            text(
                3,
                STAR,
                1_700_000_110,
                &format!("{} one more thing", token(ME)),
            ),
            text(4, ME, 1_700_000_200, &format!("{} {AFTER}", token(STAR))),
        ],
        false,
    );
    h.run_steps(4);
    h
}

fn avatar(h: &egui_kittest::Harness<'static, Option<Home>>, name: &str) -> Rect {
    (h.query_all_by_label(name))
        .map(|node| node.rect())
        .find(|rect| (rect.width() - MESSAGE_AVATAR).abs() < 0.5)
        .unwrap()
}

#[test]
fn a_mention_is_a_padded_card_with_a_label() {
    for size in [Vec2::new(390., 844.), Vec2::new(1100., 700.)] {
        let h = harness(true, size);
        let (plain, pinged, mine) = (
            avatar(&h, "Ann"),
            avatar(&h, "StarDebris"),
            avatar(&h, "Me"),
        );
        // Clear of the accent bar, and only the card moves in.
        assert!(
            (pinged.left() - plain.left() - ui::SPACE_S).abs() < 0.5,
            "{plain:?} {pinged:?}"
        );
        assert!(
            (mine.left() - plain.left()).abs() < 0.5,
            "{plain:?} {mine:?}"
        );
        let label = h.get_by_label(t!("home.mentions_you")).rect();
        assert!(
            label.top() >= pinged.top() - 0.5 && label.bottom() <= pinged.bottom(),
            "{label:?}"
        );
        // The card's padding keeps it off the message above.
        let above = h.get_by_label_contains(PLAIN).rect();
        assert!(
            pinged.top() - above.bottom() >= 10.0 + ui::SPACE_S,
            "{above:?} {pinged:?}"
        );
    }
}

#[test]
fn the_card_padding_opens_the_message_menu() {
    let mut h = harness(true, Vec2::new(1100., 700.));
    // Just left of the avatar, inside the card's padding.
    let pinged = avatar(&h, "StarDebris");
    // The card's left edge, past egui's touch slack around the row inside it.
    let plain = avatar(&h, "Ann");
    let pos = egui::pos2(plain.left() + 1.0, pinged.center().y);
    h.event(egui::Event::PointerMoved(pos));
    h.run_steps(1);
    for pressed in [true, false] {
        h.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
        h.run_steps(1);
    }
    h.run_steps(2);
    assert!(h.query_by_label(t!("home.copy_message_id")).is_some());
}

#[test]
fn mention_card_screenshots() {
    let Ok(dir) = std::env::var("RUSTTALK_MENTION_SCREENSHOTS") else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    for (theme, dark) in [("dark", true), ("light", false)] {
        for (tag, size) in [
            ("desktop-1100x700", Vec2::new(1100.0, 700.0)),
            ("phone-390x844", Vec2::new(390.0, 844.0)),
        ] {
            let mut h = harness(dark, size);
            h.run_steps(2);
            h.render()
                .unwrap()
                .save(format!("{dir}/{tag}-{theme}.png"))
                .unwrap();
        }
    }
}
