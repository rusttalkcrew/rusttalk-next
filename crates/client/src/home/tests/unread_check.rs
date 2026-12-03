//! The unread check after connecting (#758): a channel opened while it ran doesn't turn
//! unread again, and a message that came after switching away stays unread.

use super::*;

const BOB: Id = [8; 32];

fn text(id: u8, person: Id, at: i64) -> Msg {
    Msg {
        backfilled: false,
        id: [id; 32],
        person,
        at,
        reply_to: None,
        quoted_author: None,
        edit_of: None,
        body: Body::Text("Hi".into()),
        files: Vec::new(),
        live: None,
        sticker: None,
        replicas: Vec::new(),
        copy_files: Vec::new(),
    }
}

#[test]
fn a_late_unread_check_neither_unmarks_new_messages_nor_marks_shown_ones() {
    let (mut h, _sent) = files_harness(true);
    let ctx = h.ctx.clone();
    let home = h.state_mut().as_mut().unwrap();
    let address = home.servers[0].address.clone();
    let shown = crate::notify::unix_now() + 100;
    // The check starts; meanwhile the channel opens and shows Ann's newest message.
    let page = Update::Messages {
        server: address.clone(),
        channel: PROJECTS,
        items: vec![text(20, ANN, shown)],
        older: false,
        page: Some((true, None)),
    };
    home.apply(&ctx, page, 1.0);
    home.notify.mark_read(&address, &PROJECTS);
    // Switched away, Bob writes.
    home.arrived(&ctx, 0, PROJECTS, text(21, BOB, shown + 3));
    assert!(home.notify.unread(&address, &PROJECTS));
    // The check's late answer names Bob's message: still unread.
    home.apply(
        &ctx,
        Update::Latest(
            address.clone(),
            vec![(PROJECTS, shown + 3, [21; 32], false)],
        ),
        1.0,
    );
    assert!(home.notify.unread(&address, &PROJECTS));

    // Seen up to Bob's; an answer naming the message that was on screen marks nothing.
    home.notify.mark_read(&address, &PROJECTS);
    home.apply(
        &ctx,
        Update::Latest(
            address.clone(),
            vec![(PROJECTS, shown + 3, [21; 32], false)],
        ),
        1.0,
    );
    assert!(!home.notify.unread(&address, &PROJECTS));
}

#[test]
fn a_channel_opened_during_the_unread_check_stays_read() {
    let (mut h, _sent) = files_harness(true);
    let ctx = h.ctx.clone();
    let home = h.state_mut().as_mut().unwrap();
    let address = home.servers[0].address.clone();
    let shown = crate::notify::unix_now() + 100;
    let page = Update::Messages {
        server: address.clone(),
        channel: PROJECTS,
        items: vec![text(20, ANN, shown - 5), text(22, ANN, shown)],
        older: false,
        page: Some((true, None)),
    };
    home.apply(&ctx, page, 1.0);
    home.notify.mark_read(&address, &PROJECTS);
    // Switched away before the check's answer came.
    home.apply(
        &ctx,
        Update::Latest(address.clone(), vec![(PROJECTS, shown, [22; 32], false)]),
        1.0,
    );
    assert!(!home.notify.unread(&address, &PROJECTS));
}

#[test]
fn a_live_edit_or_vote_does_not_mark_a_channel_unread() {
    let (mut h, _sent) = files_harness(true);
    let ctx = h.ctx.clone();
    let home = h.state_mut().as_mut().unwrap();
    let address = home.servers[0].address.clone();
    let at = crate::notify::unix_now() + 100;
    let mut edit = text(23, ANN, at);
    edit.edit_of = Some([20; 32]);
    let mut vote = text(24, ANN, at + 1);
    vote.body = Body::PollPart(rusttalk_core::messages::PollPart::Vote {
        poll: [20; 32],
        sent: 1,
        choices: vec![0],
    });
    for msg in [edit, vote] {
        // A live message comes alone, not as a page.
        let live = Update::Messages {
            server: address.clone(),
            channel: PROJECTS,
            items: vec![msg],
            older: false,
            page: None,
        };
        home.apply(&ctx, live, 1.0);
    }
    assert!(!home.notify.unread(&address, &PROJECTS));
}
