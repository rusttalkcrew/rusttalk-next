//! My reactions, votes, edits and deletes show at once, before the server answers, and
//! go back when sending fails.

use super::*;
use crate::net::Update;
use egui_kittest::{Harness, kittest::Queryable};
use rusttalk_core::messages::{Poll, ReactionEmoji};

const TARGET: Id = [40; 32];

fn text(id: Id, person: Id, at: i64, text: &str) -> Msg {
    Msg {
        backfilled: false,
        id,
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

/// The chat with one message of `author`, where my records carry this device's person.
fn harness(
    author: Option<Id>,
) -> (
    Harness<'static, Option<Home>>,
    tokio::sync::mpsc::UnboundedReceiver<Command>,
    Id,
) {
    let (mut h, sent) = files_harness(true);
    h.ctx.data_mut(|d| d.insert_temp(files_id(PROJECTS), false));
    h.set_size(Vec2::new(1100., 700.));
    let home = h.state_mut().as_mut().unwrap();
    let me = *home.identity.certificate.person_id();
    let server = &mut home.servers[0];
    server.dir.me = me;
    server.dir.members.edit()[0].person = me;
    let chat = server.chats.get_mut(&PROJECTS).unwrap();
    chat.at_start = true;
    let author = author.unwrap_or(me);
    chat.merge(
        vec![text(TARGET, author, 1_700_000_000, "Pizza tonight?")],
        false,
    );
    h.run_steps(3);
    (h, sent, me)
}

fn sent_drafts(sent: &mut tokio::sync::mpsc::UnboundedReceiver<Command>) -> Vec<Draft> {
    std::iter::from_fn(|| sent.try_recv().ok())
        .filter_map(|command| match command {
            Command::Send(draft) => Some(draft),
            _ => None,
        })
        .collect()
}

fn who(names: &str) -> String {
    let key = ReactionEmoji::Unicode("👍".into()).key();
    let shown = crate::emoji::reacted(&key, &[]).unwrap().name();
    t!("home.reacted_with", names = names, emoji = shown)
}

fn address(h: &Harness<'static, Option<Home>>) -> url::Url {
    h.state().as_ref().unwrap().servers[0].address.clone()
}

#[test]
fn a_reaction_shows_at_once_toggles_from_what_shows_and_goes_back_on_failure() {
    let (mut h, mut sent, me) = harness(Some(ANN));
    let key = ReactionEmoji::Unicode("👍".into()).key();
    let ann = Msg {
        body: Body::PollPart(reaction_vote(&TARGET, &key, 1, true)),
        ..text([1; 32], ANN, 1_700_000_001, "")
    };
    let chat = h.state_mut().as_mut().unwrap().servers[0]
        .chats
        .get_mut(&PROJECTS);
    chat.unwrap().merge(vec![ann], false);
    h.run_steps(3);
    let mine = member_name(&h.state().as_ref().unwrap().servers[0].dir, &me);
    let both = format!("Ann, {mine}");

    // Mine shows before the server has it.
    h.get_by_label(&who("Ann")).click();
    h.run_steps(2);
    let on = sent_drafts(&mut sent).pop().expect("sent");
    h.get_by_label(&who(&both));
    // A second click right away takes it back, as a later vote than the first.
    h.get_by_label(&who(&both)).click();
    h.run_steps(2);
    let off = sent_drafts(&mut sent).pop().expect("sent");
    let clock = |draft: &Draft| match draft.poll.as_deref() {
        Some(PollPart::Vote { sent, choices, .. }) => (*sent, choices.clone()),
        _ => panic!("a vote"),
    };
    let ((first, on_choices), (second, off_choices)) = (clock(&on), clock(&off));
    assert_eq!((on_choices, off_choices), (vec![0], Vec::new()));
    assert!(second > first, "the take-back counts as the later one");
    h.get_by_label(&who("Ann"));

    // Taking it back failed: mine shows again, as the server still has it.
    let ctx = h.ctx.clone();
    let address = address(&h);
    let home = h.state_mut().as_mut().unwrap();
    home.apply(&ctx, Update::Unsent(address.clone(), off), 1.);
    h.run_steps(2);
    h.get_by_label(&who(&both));

    // The server's record of the first settles it, once.
    let record = Msg {
        body: Body::PollPart(*on.poll.clone().unwrap()),
        ..text(on.id, me, 1_700_000_050, "")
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
    // A late failure of a confirmed one changes nothing.
    home.apply(&ctx, Update::Unsent(address.clone(), on), 3.);
    h.run_steps(2);
    h.get_by_label(&who(&both));
}

#[test]
fn a_poll_vote_counts_at_once_and_not_after_it_fails() {
    let (mut h, _sent, me) = harness(Some(ANN));
    let poll = Poll {
        options: vec!["Yes".into(), "No".into()],
        multiple: false,
        ends_at: 0,
    };
    let question = Msg {
        body: Body::Poll("Pizza?".into(), poll),
        ..text([50; 32], ANN, 1_700_000_010, "")
    };
    let chat = h.state_mut().as_mut().unwrap().servers[0]
        .chats
        .get_mut(&PROJECTS)
        .unwrap();
    chat.merge(vec![question.clone()], false);
    let part = PollPart::Vote {
        poll: question.id,
        sent: 5,
        choices: vec![1],
    };
    let mut draft = poll_draft(PROJECTS, String::new(), part).unwrap();
    chat.vote(me, &mut draft, 1_700_000_020);
    assert_eq!(chat.tally(&question).unwrap().voters[1], [me]);
    let ctx = h.ctx.clone();
    let address = address(&h);
    let home = h.state_mut().as_mut().unwrap();
    home.apply(&ctx, Update::Unsent(address, draft), 1.);
    let chat = &home.servers[0].chats[&PROJECTS];
    assert_eq!(chat.tally(&question).unwrap().people, 0);
}

#[test]
fn an_edit_shows_at_once_and_goes_back_when_it_fails() {
    let (mut h, mut sent, me) = harness(None);
    let chat = h.state_mut().as_mut().unwrap().servers[0]
        .chats
        .get_mut(&PROJECTS)
        .unwrap();
    chat.editing = Some(TARGET);
    chat.draft = "Sushi tonight?".into();
    h.run_steps(3);
    h.get_by_label(t!("home.send")).click_accesskit();
    h.run_steps(3);
    let draft = sent_drafts(&mut sent).pop().expect("sent");
    assert_eq!(draft.edit_of, Some(TARGET));
    assert!(h.query_all_by_value("Sushi tonight?").next().is_some());
    h.get_by_label(t!("home.sending"));

    // It failed: the old text is back, and the edit is in the composer to try again.
    let ctx = h.ctx.clone();
    let address = address(&h);
    let home = h.state_mut().as_mut().unwrap();
    home.apply(&ctx, Update::Unsent(address.clone(), draft.clone()), 1.);
    h.run_steps(3);
    assert!(h.query_by_label(t!("home.sending")).is_none());
    let chat = &h.state().as_ref().unwrap().servers[0].chats[&PROJECTS];
    assert!(chat.messages[0].body == Body::Text("Pizza tonight?".into()));
    assert_eq!(chat.editing, Some(TARGET));
    assert_eq!(chat.draft, "Sushi tonight?");

    // Sent again and confirmed: the server's record settles it.
    h.get_by_label(t!("home.send")).click_accesskit();
    h.run_steps(3);
    let draft = sent_drafts(&mut sent).pop().expect("sent");
    let record = Msg {
        edit_of: Some(TARGET),
        reply_to: Some(crate::server::revision_id(draft.revision)),
        ..text(draft.id, me, 1_700_000_060, "Sushi tonight?")
    };
    let home = h.state_mut().as_mut().unwrap();
    let update = Update::Messages {
        server: address,
        channel: PROJECTS,
        items: vec![record],
        older: false,
        page: None,
    };
    home.apply(&ctx, update, 2.);
    h.run_steps(3);
    assert!(h.query_by_label(t!("home.sending")).is_none());
    let chat = &h.state().as_ref().unwrap().servers[0].chats[&PROJECTS];
    assert!(chat.messages[0].body == Body::Text("Sushi tonight?".into()));
}

/// The delete dialog for `TARGET`, on the fixture's home.
fn delete_dialog(fixture: &mut Harness<'static, Option<Home>>) -> Harness<'static, Home> {
    let mut home = fixture.state_mut().take().unwrap();
    home.dialog = Some(Dialog::Delete(0, PROJECTS, TARGET));
    Harness::builder()
        .with_size(Vec2::new(1100., 700.))
        .with_context_setup(ui::install)
        .build_ui_state(|ui, home| dialogs(ui.ctx(), home), home)
}

fn shown(home: &Home) -> bool {
    let chat = &home.servers[0].chats[&PROJECTS];
    (chat.messages.iter()).any(|msg| msg.id == TARGET) && !chat.deleting(&TARGET)
}

#[test]
fn a_deleted_message_goes_at_once_and_comes_back_when_the_delete_fails() {
    let (mut fixture, mut sent, _me) = harness(None);
    let mut h = delete_dialog(&mut fixture);
    let address = h.state().servers[0].address.clone();
    h.run_steps(3);
    h.get_by_label(t!("common.delete")).click_accesskit();
    h.run_steps(3);
    let deletes = std::iter::from_fn(|| sent.try_recv().ok())
        .filter(|command| matches!(command, Command::Delete(PROJECTS, TARGET, ..)))
        .count();
    assert_eq!(deletes, 1);
    assert!(!shown(h.state()), "hidden before the server answers");

    let ctx = h.ctx.clone();
    let failed = Update::NotDeleted(address.clone(), PROJECTS, TARGET);
    h.state_mut().apply(&ctx, failed, 2.);
    assert!(shown(h.state()), "back after the delete failed");

    // Deleted for real this time; a late failure doesn't bring it back.
    h.state_mut().servers[0]
        .chats
        .get_mut(&PROJECTS)
        .unwrap()
        .hide(&TARGET);
    h.state_mut()
        .apply(&ctx, Update::Deleted(address.clone(), PROJECTS, TARGET), 3.);
    h.state_mut()
        .apply(&ctx, Update::NotDeleted(address, PROJECTS, TARGET), 4.);
    assert!(!shown(h.state()));
}

/// A failed delete shows only what history holds by then: not a message whose sender's
/// device was revoked meanwhile.
#[test]
fn a_failed_delete_does_not_bring_back_a_message_history_dropped() {
    let (mut fixture, _sent, _me) = harness(Some(ANN));
    let mut h = delete_dialog(&mut fixture);
    let address = h.state().servers[0].address.clone();
    h.run_steps(3);
    h.get_by_label(t!("common.delete")).click_accesskit();
    h.run_steps(3);
    assert!(!shown(h.state()));
    let ctx = h.ctx.clone();
    let reset = Update::ResetHistory(address.clone(), vec![(PROJECTS, Vec::new())]);
    h.state_mut().apply(&ctx, reset, 1.);
    h.state_mut()
        .apply(&ctx, Update::NotDeleted(address, PROJECTS, TARGET), 2.);
    assert!(!shown(h.state()));
    let chat = &h.state().servers[0].chats[&PROJECTS];
    assert!(chat.messages.iter().all(|msg| msg.id != TARGET));
}

/// An edit, then a delete before either answered: both fail, and the message shows the
/// server's text again, not the failed edit.
#[test]
fn an_edit_and_a_delete_that_both_fail_show_the_servers_text() {
    let (mut fixture, _sent, me) = harness(None);
    let chat = fixture.state_mut().as_mut().unwrap().servers[0]
        .chats
        .get_mut(&PROJECTS);
    let chat = chat.unwrap();
    let mut edit = poll_draft(
        PROJECTS,
        "Sushi tonight?".into(),
        PollPart::End { poll: TARGET },
    )
    .unwrap();
    (edit.poll, edit.edit_of) = (None, Some(TARGET));
    chat.outgoing(me, &edit);
    let mut h = delete_dialog(&mut fixture);
    let address = h.state().servers[0].address.clone();
    h.run_steps(3);
    h.get_by_label(t!("common.delete")).click_accesskit();
    h.run_steps(3);
    let ctx = h.ctx.clone();
    h.state_mut()
        .apply(&ctx, Update::Unsent(address.clone(), edit), 1.);
    h.state_mut()
        .apply(&ctx, Update::NotDeleted(address, PROJECTS, TARGET), 2.);
    assert!(shown(h.state()));
    let chat = &h.state().servers[0].chats[&PROJECTS];
    assert!(chat.messages[0].body == Body::Text("Pizza tonight?".into()));
    assert!(chat.edit_sending(&chat.messages[0]).is_none());
}

/// An edit of `TARGET` with its ID and revision.
fn edit_draft(id: u8, text: &str) -> Draft {
    let mut draft = poll_draft(PROJECTS, text.into(), PollPart::End { poll: TARGET }).unwrap();
    (draft.id, draft.poll, draft.edit_of) = ([id; 32], None, Some(TARGET));
    draft.revision = u64::from(id);
    draft
}

fn edit_record(draft: &Draft, me: Id, at: i64) -> Msg {
    Msg {
        edit_of: Some(TARGET),
        reply_to: Some(crate::server::revision_id(draft.revision)),
        ..text(draft.id, me, at, &draft.text)
    }
}

/// Two edits on their way: the first one's answer doesn't show over the second.
#[test]
fn an_earlier_edits_answer_keeps_the_newer_edit_showing() {
    let (mut h, _sent, me) = harness(None);
    let chat = h.state_mut().as_mut().unwrap().servers[0]
        .chats
        .get_mut(&PROJECTS);
    let chat = chat.unwrap();
    let (one, two) = (edit_draft(60, "one"), edit_draft(61, "two"));
    chat.outgoing(me, &one);
    chat.outgoing(me, &two);
    chat.merge(vec![edit_record(&one, me, 1_700_000_010)], false);
    assert_eq!(chat.edit_sending(&chat.messages[0]), Some("two"));
    chat.merge(vec![edit_record(&two, me, 1_700_000_011)], false);
    assert_eq!(chat.edit_sending(&chat.messages[0]), None);
    assert!(chat.messages[0].body == Body::Text("two".into()));
}

/// The other way round (a slow DM copy): the newer edit is confirmed first, and the
/// older one still on its way doesn't show over it.
#[test]
fn an_older_edit_on_its_way_doesnt_cover_a_newer_confirmed_one() {
    let (mut h, _sent, me) = harness(None);
    let chat = h.state_mut().as_mut().unwrap().servers[0]
        .chats
        .get_mut(&PROJECTS);
    let chat = chat.unwrap();
    let (one, two) = (edit_draft(60, "one"), edit_draft(61, "two"));
    chat.outgoing(me, &one);
    chat.outgoing(me, &two);
    chat.merge(vec![edit_record(&two, me, 1_700_000_010)], false);
    assert_eq!(chat.edit_sending(&chat.messages[0]), None);
    assert!(chat.messages[0].body == Body::Text("two".into()));
    chat.merge(vec![edit_record(&one, me, 1_700_000_011)], false);
    assert_eq!(chat.edit_sending(&chat.messages[0]), None);
    assert!(chat.messages[0].body == Body::Text("two".into()));
}

/// A DM edit sent to two servers: one failing gives nothing back while the other is
/// sending, nor once the other took it; only both failing gives it back to retry.
#[test]
fn a_dm_edit_comes_back_only_when_no_copy_took_it() {
    let (mut h, _sent, me) = harness(None);
    let chat = h.state_mut().as_mut().unwrap().servers[0]
        .chats
        .get_mut(&PROJECTS);
    let chat = chat.unwrap();
    let edit = edit_draft(60, "one");
    chat.outgoing(me, &edit);
    chat.sending_to(&edit.id, 2);
    assert!(
        chat.unsent(edit.clone()).is_none(),
        "the other copy may still take it"
    );
    assert!(chat.unsent(edit.clone()).is_some(), "both failed");

    let edit = edit_draft(61, "two");
    chat.outgoing(me, &edit);
    chat.sending_to(&edit.id, 2);
    chat.merge(vec![edit_record(&edit, me, 1_700_000_010)], false);
    assert!(chat.unsent(edit).is_none(), "the other copy took it");
}

/// Up in an empty box edits my last message as it shows: with my edit on its way, and
/// not one being deleted.
#[test]
fn up_edits_the_last_message_as_it_shows() {
    let (mut h, _sent, me) = harness(None);
    let chat = h.state_mut().as_mut().unwrap().servers[0]
        .chats
        .get_mut(&PROJECTS)
        .unwrap();
    chat.merge(
        vec![text([41; 32], me, 1_700_000_005, "Deleting this")],
        false,
    );
    chat.hide(&[41; 32]);
    chat.outgoing(me, &edit_draft(60, "Sushi tonight?"));
    h.run_steps(2);
    h.ctx.memory_mut(|m| m.request_focus(composer_id(PROJECTS)));
    h.run_steps(2);
    h.key_press(egui::Key::ArrowUp);
    h.run_steps(2);
    let chat = &h.state().as_ref().unwrap().servers[0].chats[&PROJECTS];
    assert_eq!(chat.editing, Some(TARGET));
    assert_eq!(chat.draft, "Sushi tonight?");
}

/// A page replacing the history keeps a vote on its way counted, so a second click
/// takes it back rather than adding it again.
#[test]
fn a_page_load_keeps_a_vote_on_its_way() {
    let (mut h, _sent, me) = harness(Some(ANN));
    let key = ReactionEmoji::Unicode("👍".into()).key();
    let part = reaction_vote(&TARGET, &key, 5, true);
    let mut draft = poll_draft(PROJECTS, String::new(), part).unwrap();
    let ctx = h.ctx.clone();
    let address = address(&h);
    let home = h.state_mut().as_mut().unwrap();
    let chat = home.servers[0].chats.get_mut(&PROJECTS).unwrap();
    chat.vote(me, &mut draft, 1_700_000_020);
    let page = Update::Messages {
        server: address,
        channel: PROJECTS,
        items: vec![text(TARGET, ANN, 1_700_000_000, "Pizza tonight?")],
        older: false,
        page: Some((true, None)),
    };
    home.apply(&ctx, page, 1.);
    let chat = &home.servers[0].chats[&PROJECTS];
    assert_eq!(chat.reactions(&TARGET, |_| true), [(key, vec![me])]);
}

/// A DM vote sent to two servers still counts while one of them is sending.
#[test]
fn a_dm_vote_goes_back_only_when_every_copy_failed() {
    let (mut h, _sent, me) = harness(Some(ANN));
    let key = ReactionEmoji::Unicode("👍".into()).key();
    let mut draft = poll_draft(
        PROJECTS,
        String::new(),
        reaction_vote(&TARGET, &key, 5, true),
    )
    .unwrap();
    let chat = h.state_mut().as_mut().unwrap().servers[0]
        .chats
        .get_mut(&PROJECTS);
    let chat = chat.unwrap();
    chat.vote(me, &mut draft, 1_700_000_020);
    chat.sending_to(&draft.id, 2);
    chat.unvote(me, &draft.id);
    assert_eq!(chat.reactions(&TARGET, |_| true).len(), 1);
    chat.unvote(me, &draft.id);
    assert!(chat.reactions(&TARGET, |_| true).is_empty());
}

/// Previewing the server as a role sends nothing, so a click counts nothing.
#[test]
fn a_reaction_in_a_role_preview_counts_nothing() {
    let (mut h, mut sent, _me) = harness(Some(ANN));
    let key = ReactionEmoji::Unicode("👍".into()).key();
    let ann = Msg {
        body: Body::PollPart(reaction_vote(&TARGET, &key, 1, true)),
        ..text([1; 32], ANN, 1_700_000_001, "")
    };
    let server = &mut h.state_mut().as_mut().unwrap().servers[0];
    server
        .chats
        .get_mut(&PROJECTS)
        .unwrap()
        .merge(vec![ann], false);
    preview_as_member(server);
    h.run_steps(3);
    h.get_by_label(&who("Ann")).click();
    h.run_steps(2);
    assert!(sent_drafts(&mut sent).is_empty());
    let chat = &h.state().as_ref().unwrap().servers[0].chats[&PROJECTS];
    assert_eq!(chat.reactions(&TARGET, |_| true), [(key, vec![ANN])]);
}

/// A forum poll vote, or a queued vote, in a role preview: not sent, and not counted.
#[test]
fn a_dispatched_vote_in_a_role_preview_counts_nothing() {
    let (mut h, mut sent, me) = harness(Some(ANN));
    let key = ReactionEmoji::Unicode("👍".into()).key();
    let server = &mut h.state_mut().as_mut().unwrap().servers[0];
    preview_as_member(server);
    let mut draft = poll_draft(
        PROJECTS,
        String::new(),
        reaction_vote(&TARGET, &key, 5, true),
    )
    .unwrap();
    let chat = server.chats.get_mut(&PROJECTS).unwrap();
    chat.vote(me, &mut draft, 1_700_000_020);
    let parts = (server.view_as.as_ref(), &server.commands);
    super::forum::dispatch(chat, parts, me, draft);
    assert!(chat.reactions(&TARGET, |_| true).is_empty());
    assert!(sent_drafts(&mut sent).is_empty());
}

/// Show the server as someone with only the member role, who may read the channel.
fn preview_as_member(server: &mut crate::server::Server) {
    server.dir.default_role = "member".into();
    server.dir.roles = vec![crate::server::Role {
        id: "member".into(),
        name: "Member".into(),
        name_known: true,
        rank: 0,
        permissions: Vec::new(),
        custom: false,
        color: None,
        separate: false,
    }];
    // Members may read the channel, so it stays in the preview.
    for category in server.dir.categories.iter_mut() {
        for channel in &mut category.channels {
            channel.flags.push(("member".into(), 1));
        }
    }
    crate::home::view_as::show_as(server, vec!["member".into()]);
}

/// A failed older edit doesn't come back to the composer over a newer one, whether that
/// one is confirmed or still on its way.
#[test]
fn a_failed_older_edit_stays_out_of_the_composer() {
    let (mut h, _sent, me) = harness(None);
    let chat = h.state_mut().as_mut().unwrap().servers[0]
        .chats
        .get_mut(&PROJECTS)
        .unwrap();
    let (one, two) = (edit_draft(60, "one"), edit_draft(61, "two"));
    chat.outgoing(me, &one);
    chat.outgoing(me, &two);
    assert!(chat.unsent(one.clone()).is_none(), "two is on its way");
    let (three, four) = (edit_draft(62, "three"), edit_draft(63, "four"));
    chat.outgoing(me, &three);
    chat.outgoing(me, &four);
    chat.merge(vec![edit_record(&four, me, 1_700_000_010)], false);
    assert!(chat.unsent(three).is_none(), "four is confirmed");
}

/// The next edit's revision goes above my edits still on their way, also when the
/// clock stepped back.
#[test]
fn the_next_revision_goes_above_edits_on_their_way() {
    let (mut h, _sent, me) = harness(None);
    let chat = h.state_mut().as_mut().unwrap().servers[0]
        .chats
        .get_mut(&PROJECTS)
        .unwrap();
    chat.outgoing(me, &edit_draft(60, "one"));
    assert_eq!(chat.next_revision(me, TARGET, 10), 61);
    assert_eq!(chat.next_revision(me, TARGET, 1000), 1000);
}

/// A message waiting for its link preview, refused by a role preview once ready, shows
/// "Not sent" rather than sending forever; a forum post's part isn't sent either.
#[test]
fn a_queued_message_refused_by_a_role_preview_is_not_sent() {
    let (mut h, mut sent, me) = harness(Some(ANN));
    let server = &mut h.state_mut().as_mut().unwrap().servers[0];
    preview_as_member(server);
    let mut draft = edit_draft(70, "https://example.org");
    draft.edit_of = None;
    let chat = server.chats.get_mut(&PROJECTS).unwrap();
    chat.outgoing(me, &draft);
    let parts = (server.view_as.as_ref(), &server.commands);
    super::forum::dispatch(chat, parts, me, draft.clone());
    assert!(chat.outbox[0].failed);
    super::forum::send_part(chat, parts, draft);
    assert!(sent_drafts(&mut sent).is_empty());
}
