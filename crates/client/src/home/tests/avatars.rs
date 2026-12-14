//! Regression tests and offscreen visual captures for rounded-square avatars,
//! bottom-left local speaking state, and sidebar server hover feedback (#361).

use super::*;
use crate::server::{Call, CallState, Category, Channel, Member, Peer, Stats};
use eframe::egui::{Event, Modifiers, PointerButton, Pos2, TouchDeviceId, TouchId, TouchPhase};
use egui_kittest::{Harness, kittest::Queryable};
use image::{ImageFormat, Rgba, RgbaImage};
use std::io::Cursor;

const LOUNGE: Id = [2; 32];
const GENERAL: Id = [1; 32];
const DESIGN_GENERAL: Id = [4; 32];
const RUST_GENERAL: Id = [5; 32];

type Screen = (
    Home,
    crate::update::Updater,
    crate::keystore::Keystore,
    tempfile::TempDir,
);

fn sample_picture(key: u8, primary: [u8; 4], accent: [u8; 4]) -> Picture {
    let mut img = RgbaImage::new(64, 64);
    for (x, y, px) in img.enumerate_pixels_mut() {
        let diag = (x + y) / 16 % 2 == 0;
        let border = x < 6 || y < 6 || x >= 58 || y >= 58;
        *px = Rgba(if border || diag { primary } else { accent });
    }
    let mut bytes = Cursor::new(Vec::new());
    img.write_to(&mut bytes, ImageFormat::Png).unwrap();
    let image = ColorImage::from_rgba_unmultiplied([64, 64], img.as_raw());
    Picture::new([key; 32], vec![(image, 0)], Arc::new(bytes.into_inner()))
}

fn channel(id: Id, name: &str, voice: bool) -> Channel {
    Channel {
        id,
        name: name.into(),
        topic: String::new(),
        voice,
        page: false,
        forum: false,
        audio_kbps: 64,
        member_limit: 0,
        slow_mode_secs: 0,
        nsfw: false,
        focus_until: None,
        // Everyone reads it, as members get the Member role.
        flags: vec![("member".into(), 15)],
    }
}

fn demo_window(size: Vec2, dark: bool) -> Harness<'static, Option<Screen>> {
    let mut harness = Harness::builder()
        .with_size(size)
        .with_step_dt(0.05)
        .build_ui_state(
            |ui, screen: &mut Option<Screen>| {
                if let Some((home, updates, keystore, _dir)) = screen {
                    super::super::show(ui, home, updates, keystore);
                }
            },
            None,
        );
    ui::install(&harness.ctx);
    let (_, identity) = rusttalk_core::identity::DeviceIdentity::create("Desktop").unwrap();
    let me_id = *identity.certificate.person_id();
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_path_buf();
    let mut home = Home::new(identity, &harness.ctx, data.clone()).unwrap();
    let mut settings = home.voice.audio.settings();
    settings.theme_mode = if dark { "dark" } else { "light" }.into();
    settings.call_sounds.volume = 0.0;
    home.voice.audio.set_settings(settings);
    let mut prefs = home.notify.prefs().clone();
    prefs.desktop = false;
    home.notify.set_prefs(prefs);

    let me_pic = sample_picture(11, [0x2b, 0x63, 0xc6, 255], [0x7e, 0xaa, 0xf5, 255]);
    let friends_icon = sample_picture(21, [0xb7, 0x41, 0x0e, 255], [0xf0, 0x8a, 0x4b, 255]);
    let design_icon = sample_picture(22, [0x1d, 0x7a, 0x45, 255], [0x5f, 0xcf, 0x8e, 255]);

    let make_server = |idx: u8, url: &str, name: &str, icon: Option<Picture>, chan: Id| {
        let (commands, _sent) = tokio::sync::mpsc::unbounded_channel();
        let known = KnownServer {
            address: url.parse().unwrap(),
            server_id: [idx; 32],
            tls_fingerprint: None,
        };
        let mut server = super::super::new_server(known, name, commands);
        server.status = Status::Online;
        server.dir.me = me_id;
        server.dir.icon = icon;
        server.dir.members = vec![
            Member {
                banner_picture: Default::default(),
                person: me_id,
                name: Some("Alex".into()),
                devices: Vec::new(),
                roles: vec!["member".into()],
                avatar: Some(me_pic.clone()),
                presence: Presence::Online,
                hide_offline: false,
                bio: None,
                status: None,
                local_time: None,
                banner: None,
                guestbook: None,
                voice_muted: false,
                timeout_until: None,
            },
            Member {
                banner_picture: Default::default(),
                person: ANN,
                name: Some("Ann".into()),
                devices: Vec::new(),
                roles: vec!["member".into()],
                avatar: None,
                presence: Presence::Away,
                hide_offline: false,
                bio: None,
                status: None,
                local_time: None,
                banner: None,
                guestbook: None,
                voice_muted: false,
                timeout_until: None,
            },
        ]
        .into();
        server.dir.categories = vec![Category {
            id: None,
            name: String::new(),
            channels: vec![channel(chan, "general", false)],
        }];
        server.open = Some(chan);
        server
    };

    let mut friends = make_server(
        2,
        "https://friends.example.org/",
        "Friends",
        Some(friends_icon),
        GENERAL,
    );
    friends.dir.categories[0]
        .channels
        .push(channel(LOUNGE, "Lounge", true));
    friends.voice.insert(
        LOUNGE,
        vec![
            Peer {
                person: me_id,
                connecting: false,
                unknown: false,
                status: Default::default(),
                apps: Vec::new(),
                screens: Vec::new(),
                camera: None,
                terminal: None,
                diagram: None,
            },
            Peer {
                person: ANN,
                connecting: false,
                unknown: false,
                status: Default::default(),
                apps: Vec::new(),
                screens: Vec::new(),
                camera: None,
                terminal: None,
                diagram: None,
            },
        ],
    );
    let mut chat = Chat::default();
    chat.opened = true;
    chat.messages = vec![
        Msg {
            id: [10; 32],
            person: me_id,
            at: 1_700_000_000,
            body: Body::Text("Testing rounded-square avatars and local speaker highlight.".into()),
            backfilled: false,
            reply_to: None,
            quoted_author: None,
            edit_of: None,
            files: Vec::new(),
            live: None,
            sticker: None,
            replicas: Vec::new(),
            copy_files: Vec::new(),
        },
        Msg {
            id: [11; 32],
            person: ANN,
            at: 1_700_000_060,
            body: Body::Text("Initials avatars match the same rounded square!".into()),
            backfilled: false,
            reply_to: None,
            quoted_author: None,
            edit_of: None,
            files: Vec::new(),
            live: None,
            sticker: None,
            replicas: Vec::new(),
            copy_files: Vec::new(),
        },
    ];
    friends.chats.insert(GENERAL, chat);

    let design = make_server(
        3,
        "https://design.example.org/",
        "Design",
        Some(design_icon),
        DESIGN_GENERAL,
    );
    let rust = make_server(
        4,
        "https://rust.example.org/",
        "Rust Crew",
        None,
        RUST_GENERAL,
    );

    let future = crate::notify::unix_now() + 100;
    home.notify
        .arrived(&design.address, DESIGN_GENERAL, future, true);
    home.notify
        .arrived(&design.address, DESIGN_GENERAL, future + 1, true);
    home.notify
        .arrived(&design.address, DESIGN_GENERAL, future + 2, true);
    home.notify
        .arrived(&rust.address, RUST_GENERAL, future, false);

    home.voice.call = Some(Call {
        server: friends.address.clone(),
        channel: LOUNGE,
        state: CallState::Connected,
        stats: Stats::default(),
        can_talk: true,
        can_share_video: true,
    });
    home.voice.audio.set_talked_for_test(true);

    home.servers = vec![friends, design, rust];
    home.view = View::Server(0);
    if size.x < ui::PHONE_WIDTH {
        home.layout.list = true;
    }

    *harness.state_mut() = Some((
        home,
        crate::update::Updater::new(&data),
        crate::keystore::without_keychain(&data),
        dir,
    ));
    harness.run_steps(4);
    harness
}

fn rect_shapes_in(
    h: &Harness<'static, Option<Screen>>,
    area: Rect,
) -> Vec<eframe::egui::epaint::RectShape> {
    h.output()
        .shapes
        .iter()
        .filter_map(|clipped| match &clipped.shape {
            Shape::Rect(r) if area.intersects(r.rect) => Some(r.clone()),
            _ => None,
        })
        .collect()
}

fn has_rail_hover_outline(shapes: &[eframe::egui::epaint::RectShape], button: Rect) -> bool {
    let expected = button.expand(1.5);
    shapes.iter().any(|r| {
        (r.rect.left() - expected.left()).abs() < 0.5
            && (r.rect.top() - expected.top()).abs() < 0.5
            && (r.rect.width() - expected.width()).abs() < 0.5
            && (r.rect.height() - expected.height()).abs() < 0.5
            && r.stroke.width > 0.0
            && r.stroke.color.a() > 0
    })
}

fn has_rail_hover_sheen(shapes: &[eframe::egui::epaint::RectShape], button: Rect) -> bool {
    shapes.iter().any(|r| {
        (r.rect.left() - button.left()).abs() < 0.5
            && (r.rect.top() - button.top()).abs() < 0.5
            && (r.rect.width() - button.width()).abs() < 0.5
            && (r.rect.height() - button.height()).abs() < 0.5
            && r.fill.a() > 0
            && r.fill.a() < 255
    })
}

fn home_mut<'a>(h: &'a mut Harness<'static, Option<Screen>>) -> &'a mut Home {
    &mut h.state_mut().as_mut().unwrap().0
}

#[test]
fn avatar_radius_scales_consistently_as_rounded_square() {
    for size in [
        16.0, 22.0, 24.0, 30.0, 32.0, 38.0, 40.0, 48.0, 56.0, 64.0, 96.0, 300.0,
    ] {
        let r = ui::avatar_radius(size);
        assert!(
            (r - size * 0.25).abs() < 1e-4,
            "size {size} should use 25% rounded-square radius, got {r}"
        );
        assert!(r < size * 0.5, "avatar radius must never be a full circle");
    }
    assert_eq!(ui::avatar_radius(0.0), 0.0);
    assert_eq!(ui::avatar_radius(-10.0), 0.0);
    assert!(rail_radius(RAIL_BUTTON, 1.0) < rail_radius(RAIL_BUTTON, 0.0));
    assert!(rail_radius(RAIL_BUTTON, 1.0) >= 8.0);
}

#[test]
fn canonical_local_speaking_state_covers_voice_modes_and_call_transitions() {
    let mut h = demo_window(Vec2::new(1100.0, 700.0), true);
    let home = home_mut(&mut h);

    // Active connected call with speech -> speaking.
    home.voice.audio.set_talked_for_test(true);
    assert!(home.voice.local_speaking(&home.servers));

    // Viewing another server still lights up the local account avatar while in the call.
    home.view = View::Server(1);
    assert!(home.voice.local_speaking(&home.servers));
    home.view = View::Server(0);

    // Connecting or reconnecting suppresses speaking.
    home.voice.call.as_mut().unwrap().state = CallState::Connecting;
    assert!(!home.voice.local_speaking(&home.servers));
    home.voice.call.as_mut().unwrap().state = CallState::Reconnecting;
    assert!(!home.voice.local_speaking(&home.servers));
    home.voice.call.as_mut().unwrap().state = CallState::Connected;
    assert!(home.voice.local_speaking(&home.servers));

    // Listen-only channel suppresses speaking.
    home.voice.call.as_mut().unwrap().can_talk = false;
    assert!(!home.voice.local_speaking(&home.servers));
    home.voice.call.as_mut().unwrap().can_talk = true;
    assert!(home.voice.local_speaking(&home.servers));

    // Moderator voice mute suppresses speaking.
    home.servers[0].dir.members.edit()[0].voice_muted = true;
    assert!(!home.voice.local_speaking(&home.servers));
    home.servers[0].dir.members.edit()[0].voice_muted = false;
    assert!(home.voice.local_speaking(&home.servers));

    // Local mute and deafen suppress speaking immediately.
    home.voice.audio.set_muted(true);
    assert!(!home.voice.local_speaking(&home.servers));
    home.voice.audio.set_muted(false);
    home.voice.audio.set_talked_for_test(true);
    assert!(home.voice.local_speaking(&home.servers));

    home.voice.audio.set_deafened(true);
    assert!(!home.voice.local_speaking(&home.servers));
    home.voice.audio.set_deafened(false);
    home.voice.audio.set_talked_for_test(true);
    assert!(home.voice.local_speaking(&home.servers));

    // Phone withdrawal interlock pauses channel mic and suppresses speaking.
    home.voice.audio.request_phone_withdrawal();
    assert!(!home.voice.local_speaking(&home.servers));
    home.voice.audio.pause_phone_withdrawal(false);
    home.voice.audio.accept_phone_withdrawal_request();
    assert!(home.voice.local_speaking(&home.servers));

    // Push-to-talk requires holding key_down or hotkey_down.
    let mut settings = home.voice.audio.settings();
    settings.push_to_talk = true;
    home.voice.audio.set_settings(settings.clone());
    assert!(!home.voice.local_speaking(&home.servers));
    home.voice.audio.set_key_down(true);
    assert!(home.voice.local_speaking(&home.servers));
    home.voice.audio.set_key_down(false);
    assert!(!home.voice.local_speaking(&home.servers));
    home.voice.audio.set_hotkey_down(true);
    assert!(!home.voice.local_speaking(&home.servers));
    home.voice.audio.set_talked_for_test(true);
    assert!(home.voice.local_speaking(&home.servers));
    home.voice.audio.set_hotkey_down(false);
    assert!(!home.voice.local_speaking(&home.servers));
    settings.push_to_talk = false;
    home.voice.audio.set_settings(settings);

    // Losing / ending the call stops local speaking even if mic testing triggers talked.
    home.voice.end_call();
    home.voice.audio.set_talked_for_test(true);
    assert!(!home.voice.local_speaking(&home.servers));
}

#[test]
fn bottom_left_avatar_lights_up_only_in_a_short_sidebar_in_both_themes() {
    let sizes = [
        Vec2::new(390.0, 844.0),
        Vec2::new(820.0, 1180.0),
        Vec2::new(1100.0, 700.0),
        // A phone held sideways: the voice panel is short and has no pictures.
        Vec2::new(844.0, 390.0),
    ];
    for (dark, size) in [true, false]
        .into_iter()
        .flat_map(|dark| sizes.map(|size| (dark, size)))
    {
        let mut h = demo_window(size, dark);
        let account_label = t!("status.button", name = "Alex", status = t!("status.online"));
        let account_rect = h
            .get_by_role_and_label(egui::Role::Button, &account_label)
            .rect();
        let avatar_band =
            Rect::from_min_size(account_rect.min, Vec2::new(50.0, account_rect.height()));

        let find_presence_dot = |h: &Harness<'static, Option<Screen>>| {
            h.output()
                .shapes
                .iter()
                .enumerate()
                .find_map(|(i, s)| match &s.shape {
                    Shape::Circle(c)
                        if avatar_band.contains(c.center) && (c.radius - 5.0).abs() < 0.5 =>
                    {
                        Some((i, c.fill))
                    }
                    _ => None,
                })
        };
        let find_speaking_ring = |h: &Harness<'static, Option<Screen>>, success: Color32| {
            h.output()
                .shapes
                .iter()
                .enumerate()
                .find_map(|(i, s)| match &s.shape {
                    Shape::Rect(r)
                        if avatar_band.expand(4.0).intersects(r.rect)
                            && (r.stroke.width - 2.0).abs() < 0.2
                            && r.stroke.color == success
                            && r.fill == Color32::TRANSPARENT =>
                    {
                        Some(i)
                    }
                    _ => None,
                })
        };

        home_mut(&mut h).voice.audio.set_talked_for_test(false);
        h.run_steps(2);
        let (_, success) = find_presence_dot(&h).expect("online presence dot must be painted");
        assert!(
            find_speaking_ring(&h, success).is_none(),
            "silent bottom-left avatar must not paint a speaking outline (dark={dark})"
        );

        // Talking lights up the voice panel's picture, not this one, unless the
        // panel is too short for pictures.
        home_mut(&mut h).voice.audio.set_talked_for_test(true);
        h.run_steps(2);
        let short = size.y < 480.0;
        assert_eq!(
            find_speaking_ring(&h, success).is_some(),
            short,
            "the bottom-left avatar's speaking outline at {size:?} (dark={dark})"
        );

        // Hit target stays identical across speaking transitions.
        let after_rect = h
            .get_by_role_and_label(egui::Role::Button, &account_label)
            .rect();
        assert_eq!(account_rect, after_rect);
    }
}

#[test]
fn sidebar_server_hover_gives_subtle_feedback_without_layout_shift_and_clears_on_exit() {
    for dark in [true, false] {
        let mut h = demo_window(Vec2::new(1100.0, 700.0), dark);
        home_mut(&mut h).voice.audio.set_talked_for_test(false);
        h.run_steps(4);

        for name in ["Design", "Rust Crew"] {
            let before_rect = h.get_by_role_and_label(egui::Role::Button, name).rect();
            let probe = before_rect.expand(4.0);
            // Move pointer away to capture rest state.
            h.hover_at(Pos2::new(600.0, 350.0));
            h.run_steps(8);
            let rest = rect_shapes_in(&h, probe);
            assert!(
                !has_rail_hover_outline(&rest, before_rect),
                "unselected {name} must have no hover outline at rest (dark={dark})"
            );

            // Hover over server icon: visuals change, rect does NOT shift.
            h.hover_at(before_rect.center());
            h.run_steps(8);
            let hovered_rect = h.get_by_role_and_label(egui::Role::Button, name).rect();
            assert_eq!(
                before_rect, hovered_rect,
                "hovering {name} must not shift layout"
            );
            let hovered = rect_shapes_in(&h, probe);
            assert!(
                has_rail_hover_outline(&hovered, before_rect),
                "hovering {name} must paint subtle outer hover outline (dark={dark})"
            );
            assert_ne!(
                rest, hovered,
                "hovering {name} must give visible feedback (dark={dark})"
            );

            // Hover exit: smoothly returns to exact rest shapes.
            h.hover_at(Pos2::new(600.0, 350.0));
            h.run_steps(8);
            let exited = rect_shapes_in(&h, probe);
            assert_eq!(
                rest, exited,
                "hover exit on {name} must restore rest appearance (dark={dark})"
            );
        }

        // Hovering an unavailable server preserves the "!" badge and tooltip while giving feedback.
        home_mut(&mut h).servers[2].status = Status::Offline;
        h.run_steps(4);
        let offline_rect = h
            .get_by_role_and_label(egui::Role::Button, "Rust Crew")
            .rect();
        h.hover_at(offline_rect.center());
        h.run_steps(8);
        assert_eq!(
            h.get_by_role_and_label(egui::Role::Button, "Rust Crew")
                .rect(),
            offline_rect
        );
        assert!(h.output().shapes.iter().any(|shape| {
            matches!(
                &shape.shape,
                Shape::Text(text) if offline_rect.contains(text.pos) && text.galley.text() == "!"
            )
        }));
        h.get_by_label(t!("home.server_unavailable"));

        // Clicking still navigates to the hovered server cleanly.
        h.get_by_role_and_label(egui::Role::Button, "Design")
            .click();
        h.run_steps(4);
        assert!(home_mut(&mut h).view == View::Server(1));
    }
}

#[test]
fn touch_tap_on_server_icon_navigates_without_stuck_hover_and_fits_phone_tablet_desktop() {
    for dark in [true, false] {
        for size in [
            Vec2::new(390.0, 844.0),
            Vec2::new(820.0, 1180.0),
            Vec2::new(1100.0, 700.0),
        ] {
            let mut h = demo_window(size, dark);
            let design_rect = h.get_by_role_and_label(egui::Role::Button, "Design").rect();
            let pos = design_rect.center();
            assert!(
                pos.x >= 0.0 && pos.x <= size.x && pos.y >= 0.0 && pos.y <= size.y,
                "server icon must fit within viewport {size:?}"
            );
            // Simulate a real touch tap (Start -> End + PointerGone).
            let events = &mut h.input_mut().events;
            events.push(Event::Touch {
                device_id: TouchDeviceId(0),
                id: TouchId(0),
                phase: TouchPhase::Start,
                pos,
                force: None,
            });
            events.push(Event::PointerMoved(pos));
            events.push(Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            });
            h.step();
            let events = &mut h.input_mut().events;
            events.push(Event::Touch {
                device_id: TouchDeviceId(0),
                id: TouchId(0),
                phase: TouchPhase::End,
                pos,
                force: None,
            });
            events.push(Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            });
            events.push(Event::PointerGone);
            h.run_steps(8);
            assert!(home_mut(&mut h).view == View::Server(1));
            let after_shapes = rect_shapes_in(&h, design_rect.expand(4.0));
            assert!(
                !has_rail_hover_sheen(&after_shapes, design_rect),
                "touch tap must not leave hover sheen stuck on Design (dark={dark}, size={size:?})"
            );
        }
    }
}

#[test]
fn message_author_name_and_picture_open_the_same_profile() {
    for dark in [true, false] {
        for size in [
            Vec2::new(390.0, 844.0),
            Vec2::new(820.0, 1180.0),
            Vec2::new(1100.0, 700.0),
        ] {
            let mut h = demo_window(size, dark);
            home_mut(&mut h).layout.list = false;
            h.run_steps(4);
            // The chat only: the voice panel in the sidebar has small pictures too.
            let home = home_mut(&mut h);
            let sidebar = if home.layout.phone {
                0.0
            } else {
                RAIL_WIDTH + home.layout.channels
            };
            let authors = |h: &Harness<'static, Option<Screen>>| {
                let mut hits = h
                    .query_all_by_role_and_label(egui::Role::Button, "Ann")
                    .map(|n| n.rect())
                    .filter(|rect| rect.width() <= MESSAGE_AVATAR + 1.0 && rect.left() >= sidebar)
                    .collect::<Vec<_>>();
                hits.sort_by(|a, b| a.left().total_cmp(&b.left()));
                hits
            };
            let [avatar, name] = authors(&h).try_into().expect("chat avatar and author name");
            let capture = |h: &mut Harness<'static, Option<Screen>>, phase| {
                if size.x != 820.0
                    && let Some(dir) = std::env::var_os("RUSTTALK_MESSAGE_PROFILE_SCREENSHOTS")
                {
                    let dir = PathBuf::from(dir).join(phase);
                    std::fs::create_dir_all(&dir).unwrap();
                    let theme = if dark { "dark" } else { "light" };
                    h.render()
                        .unwrap()
                        .save(dir.join(format!("profile-{}-{theme}.png", size.x)))
                        .unwrap();
                }
            };
            capture(&mut h, "before");
            h.hover_at(name.center());
            h.run_steps(3);
            assert_eq!(
                h.output().platform_output.cursor_icon,
                egui::CursorIcon::PointingHand
            );
            let name_button = h
                .query_all_by_role_and_label(egui::Role::Button, "Ann")
                .find(|n| n.rect() == name)
                .unwrap();
            name_button.focus();
            h.run_steps(3);
            h.key_press(Key::Enter);
            h.run_steps(3);
            h.get_by_label(&t!("person.more", name = "Ann"));

            capture(&mut h, "after");

            h.key_press(Key::Escape);
            h.run_steps(3);
            assert!(h.query_by_label(&t!("person.more", name = "Ann")).is_none());
            let button = h
                .query_all_by_role_and_label(egui::Role::Button, "Ann")
                .find(|n| n.rect() == avatar)
                .unwrap();
            button.click_secondary();
            h.run_steps(3);
            h.get_by_label(t!("common.reply"));
            assert!(h.query_by_label(&t!("person.more", name = "Ann")).is_none());

            h.key_press(Key::Escape);
            h.run_steps(3);
            h.query_all_by_role_and_label(egui::Role::Button, "Ann")
                .find(|n| n.rect() == avatar)
                .unwrap()
                .click();
            h.run_steps(3);
            h.get_by_label(&t!("person.more", name = "Ann"));
        }
    }
}

#[test]
fn dm_and_forum_author_buttons_open_profile_actions() {
    let size = Vec2::new(1100.0, 700.0);
    let mut dm = demo_window(size, true);
    let home = home_mut(&mut dm);
    let server = &mut home.servers[0];
    server.dir.dms.push(crate::server::Dm {
        channel: [6; 32],
        peer: ANN,
    });
    let mut message = server.chats[&GENERAL].messages[1].clone();
    message.replicas.push(server.address.clone());
    home.threads
        .entry(ANN)
        .or_default()
        .chat
        .messages
        .push(message);
    home.view = View::Direct(Some(ANN));
    dm.run_steps(4);
    dm.query_all_by_role_and_label(egui::Role::Button, "Ann")
        .find(|button| button.rect().width() == MESSAGE_AVATAR)
        .expect("DM author avatar")
        .click();
    dm.run_steps(3);
    dm.get_by_label(&t!("person.more", name = "Ann"));

    let mut forum = demo_window(size, true);
    let home = home_mut(&mut forum);
    let server = &mut home.servers[0];
    server.dir.categories[0].channels[0].forum = true;
    let messages = &mut server.chats.get_mut(&GENERAL).unwrap().messages;
    messages[0].person = ANN;
    messages[1].person = server.dir.me;
    messages[1].reply_to = Some(messages[0].id);
    forum.run_steps(4);
    forum
        .query_all_by_role_and_label(egui::Role::Button, "Ann")
        .find(|button| button.rect().width() < MESSAGE_AVATAR)
        .expect("forum post author")
        .click();
    forum.run_steps(3);
    forum.get_by_label(&t!("person.more", name = "Ann"));
    forum.key_press(Key::Escape);
    forum.run_steps(3);
    forum.get_by_label_contains("1 reply").click();
    forum.run_steps(3);
    forum
        .query_all_by_role_and_label(egui::Role::Button, "Alex")
        .find(|button| button.rect().width() == MESSAGE_AVATAR)
        .expect("forum reply avatar")
        .click();
    forum.run_steps(3);
    forum.get_by_label(t!("settings.edit_profile")).click();
    forum.run_steps(3);
    assert!(matches!(home_mut(&mut forum).settings, Some(Tab::Profile)));
}

#[test]
fn avatar_surfaces_capture_screenshots() {
    let Ok(dir) = std::env::var("RUSTTALK_AVATAR_SCREENSHOTS") else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    for (theme, dark) in [("dark", true), ("light", false)] {
        for (tag, size) in [
            ("desktop-1100x700", Vec2::new(1100.0, 700.0)),
            ("phone-390x844", Vec2::new(390.0, 844.0)),
        ] {
            let mut h = demo_window(size, dark);
            home_mut(&mut h).servers[2].status = Status::Offline;
            home_mut(&mut h).voice.audio.set_talked_for_test(true);
            h.run_steps(2);
            if size.x >= ui::DESKTOP_WIDTH {
                let design_pos = h
                    .get_by_role_and_label(egui::Role::Button, "Design")
                    .rect()
                    .center();
                h.hover_at(design_pos);
                h.run_steps(6);
                home_mut(&mut h).voice.audio.set_talked_for_test(true);
                h.step();
            }
            h.render()
                .unwrap()
                .save(format!("{dir}/{tag}-{theme}.png"))
                .unwrap();
        }
    }
}

/// Do not disturb on me and on Ann: the bar, member list, voice row, status menu and
/// profile card.
#[test]
fn do_not_disturb_captures_screenshots() {
    let Ok(dir) = std::env::var("RUSTTALK_DND_SCREENSHOTS") else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    for (theme, dark) in [("dark", true), ("light", false)] {
        for (tag, size) in [
            ("desktop-1100x700", Vec2::new(1100.0, 700.0)),
            ("phone-390x844", Vec2::new(390.0, 844.0)),
        ] {
            let mut h = demo_window(size, dark);
            let home = home_mut(&mut h);
            home.status = Some(Choice::Dnd);
            for server in &mut home.servers {
                let mut members = server.dir.members.edit();
                for member in members.iter_mut() {
                    member.presence = Presence::Dnd;
                }
            }
            h.run_steps(3);
            let save = |h: &mut Harness<'static, Option<Screen>>, part: &str| {
                h.render()
                    .unwrap()
                    .save(format!("{dir}/{tag}-{theme}{part}.png"))
                    .unwrap();
            };
            save(&mut h, "");
            let me = t!("status.button", name = "Alex", status = t!("status.dnd"));
            h.get_by_label(&me).click();
            h.run_steps(4);
            save(&mut h, "-menu");
            h.key_press(Key::Escape);
            h.run_steps(3);
            // Her picture in the chat, or her voice row on a phone's channel list.
            h.query_all_by_role_and_label(egui::Role::Button, "Ann")
                .min_by(|a, b| a.rect().width().total_cmp(&b.rect().width()))
                .expect("Ann")
                .click();
            h.run_steps(4);
            save(&mut h, "-card");
        }
    }
}

/// A custom status (#774): set from the status menu, shown in the bar, the member list
/// and on Ann's card with the time left. Set `RUSTTALK_CUSTOM_STATUS_SCREENSHOTS` to a
/// folder to save captures in both themes at desktop and phone size.
#[test]
fn a_custom_status_is_set_from_the_menu_and_shows_everywhere() {
    use crate::profile::CustomStatus;
    use egui_kittest::kittest::by;
    let dir = std::env::var("RUSTTALK_CUSTOM_STATUS_SCREENSHOTS").ok();
    if let Some(dir) = &dir {
        std::fs::create_dir_all(dir).unwrap();
    }
    let themes: &[(&str, bool)] = match dir {
        Some(_) => &[("dark", true), ("light", false)],
        None => &[("dark", true)],
    };
    let sizes: &[(&str, Vec2)] = match dir {
        Some(_) => &[
            ("desktop-1100x700", Vec2::new(1100.0, 700.0)),
            ("phone-390x844", Vec2::new(390.0, 844.0)),
        ],
        None => &[("desktop-1100x700", Vec2::new(1100.0, 700.0))],
    };
    for &(theme, dark) in themes {
        for &(tag, size) in sizes {
            let mut h = demo_window(size, dark);
            let now = crate::notify::unix_now();
            let tea = CustomStatus::new("Making tea 🍵", Some(now + 25 * 60));
            for server in &mut home_mut(&mut h).servers {
                let mut members = server.dir.members.edit();
                for member in members.iter_mut() {
                    if member.name.as_deref() == Some("Ann") {
                        member.status = Some(tea.clone());
                    }
                }
            }
            h.run_steps(3);
            let save = |h: &mut Harness<'static, Option<Screen>>, part: &str| {
                if let Some(dir) = &dir {
                    h.render()
                        .unwrap()
                        .save(format!("{dir}/{tag}-{theme}{part}.png"))
                        .unwrap();
                }
            };
            let me = t!("status.button", name = "Alex", status = t!("status.online"));
            h.get_by_label(&me).click();
            h.run_steps(4);
            save(&mut h, "-menu");
            h.get_by_label(t!("custom_status.set")).click();
            h.run_steps(4);
            let field = by()
                .role(egui::accesskit::Role::TextInput)
                .label(t!("custom_status.label"));
            h.get(field.clone()).focus();
            h.run_steps(2);
            h.get(field).type_text("Deep work 🎧");
            h.run_steps(3);
            save(&mut h, "-dialog");
            h.get_by_label(t!("custom_status.save")).click();
            h.run_steps(4);
            let mine = home_mut(&mut h).voice.audio.settings().custom_status;
            assert_eq!(mine.text, "Deep work 🎧");
            assert!(mine.until.is_some_and(|until| until > now));
            // Saving also syncs to my other devices, which these demo servers aren't
            // registered for, so the rest is drawn in a fresh window as servers echo it back.
            let mut h = demo_window(size, dark);
            let home = home_mut(&mut h);
            let mut settings = home.voice.audio.settings();
            settings.custom_status = mine.clone();
            home.voice.audio.set_settings(settings);
            for server in &mut home.servers {
                let mut members = server.dir.members.edit();
                for member in members.iter_mut() {
                    if member.name.as_deref() == Some("Alex") {
                        member.status = Some(mine.clone());
                    } else if member.name.as_deref() == Some("Ann") {
                        member.status = Some(tea.clone());
                    }
                }
            }
            h.run_steps(4);
            save(&mut h, "");
            if size.x >= ui::DESKTOP_WIDTH {
                let shown = h.query_all_by_label_contains("Deep work").count();
                assert!(shown >= 2, "bar and member list");
            }
            h.query_all_by_role_and_label(egui::Role::Button, "Ann")
                .min_by(|a, b| a.rect().width().total_cmp(&b.rect().width()))
                .expect("Ann")
                .click();
            h.run_steps(4);
            assert!(
                h.query_all_by_label_contains("Clears in").count() >= 1,
                "time left on the card"
            );
            save(&mut h, "-card");
        }
    }
}

/// Local time (#779): Ann shows hers on her card, and my own switch and time zone in
/// Settings → Profile. Set `RUSTTALK_LOCAL_TIME_SCREENSHOTS` to a folder to save
/// captures in both themes at desktop and phone size.
#[test]
fn a_local_time_shows_on_the_card_and_in_settings() {
    let dir = std::env::var("RUSTTALK_LOCAL_TIME_SCREENSHOTS").ok();
    if let Some(dir) = &dir {
        std::fs::create_dir_all(dir).unwrap();
    }
    let themes: &[(&str, bool)] = match dir {
        Some(_) => &[("dark", true), ("light", false)],
        None => &[("dark", true)],
    };
    let sizes: &[(&str, Vec2)] = match dir {
        Some(_) => &[
            ("desktop-1100x700", Vec2::new(1100.0, 700.0)),
            ("phone-390x844", Vec2::new(390.0, 844.0)),
        ],
        None => &[("desktop-1100x700", Vec2::new(1100.0, 700.0))],
    };
    let ahead = crate::profile::device_offset() + 540;
    let ann = if crate::profile::valid_offset(ahead) {
        ahead
    } else {
        -300
    };
    for &(theme, dark) in themes {
        for &(tag, size) in sizes {
            let mut h = demo_window(size, dark);
            let home = home_mut(&mut h);
            let mut settings = home.voice.audio.settings();
            settings.local_time.shown = true;
            home.voice.audio.set_settings(settings);
            for server in &mut home.servers {
                let mut members = server.dir.members.edit();
                for member in members.iter_mut() {
                    if member.name.as_deref() == Some("Ann") {
                        member.local_time = Some(ann);
                    }
                }
            }
            h.run_steps(3);
            let save = |h: &mut Harness<'static, Option<Screen>>, part: &str| {
                if let Some(dir) = &dir {
                    h.render()
                        .unwrap()
                        .save(format!("{dir}/{tag}-{theme}{part}.png"))
                        .unwrap();
                }
            };
            h.query_all_by_role_and_label(egui::Role::Button, "Ann")
                .min_by(|a, b| a.rect().width().total_cmp(&b.rect().width()))
                .expect("Ann")
                .click();
            h.run_steps(4);
            // The time line, not the More for Ann button.
            h.get_by_label_contains("🕒 ");
            assert!(h.query_all_by_label_contains("for Ann").count() == 2);
            save(&mut h, "-card");
            h.key_press(Key::Escape);
            home_mut(&mut h).settings = Some(Tab::Profile);
            h.run_steps(4);
            let switch = || {
                egui_kittest::kittest::by()
                    .role(egui::accesskit::Role::Switch)
                    .label(t!("settings.local_time"))
            };
            // Phones open on the list of pages first; the profile is under My account.
            if h.query(switch()).is_none() {
                h.query_all_by_label(t!("settings.my_account"))
                    .next()
                    .expect("My account")
                    .click();
                h.run_steps(4);
            }
            h.get(switch()).scroll_to_me();
            h.run_steps(3);
            assert!(h.query_all_by_label(t!("settings.time_zone")).count() >= 1);
            save(&mut h, "-settings");
        }
    }
}

/// Generated banners (#782): Ann's card with the default from her key, then with each
/// style. Set `RUSTTALK_BANNER_SCREENSHOTS` to a folder to save captures in both themes
/// at desktop and phone size.
#[test]
fn a_banner_tops_every_profile_card() {
    use crate::banner::{Banner, STYLES};
    let dir = std::env::var("RUSTTALK_BANNER_SCREENSHOTS").ok();
    if let Some(dir) = &dir {
        std::fs::create_dir_all(dir).unwrap();
    }
    let themes: &[(&str, bool)] = match dir {
        Some(_) => &[("dark", true), ("light", false)],
        None => &[("dark", true)],
    };
    let sizes: &[(&str, Vec2)] = match dir {
        Some(_) => &[
            ("desktop-1100x700", Vec2::new(1100.0, 700.0)),
            ("phone-390x844", Vec2::new(390.0, 844.0)),
        ],
        None => &[("desktop-1100x700", Vec2::new(1100.0, 700.0))],
    };
    let set_ann = |h: &mut Harness<'static, Option<Screen>>, banner: Option<Banner>| {
        for server in &mut home_mut(h).servers {
            let mut members = server.dir.members.edit();
            for member in members.iter_mut() {
                if member.name.as_deref() == Some("Ann") {
                    member.banner = banner;
                }
            }
        }
    };
    for &(theme, dark) in themes {
        for &(tag, size) in sizes {
            let mut h = demo_window(size, dark);
            h.run_steps(3);
            let save = |h: &mut Harness<'static, Option<Screen>>, part: &str| {
                if let Some(dir) = &dir {
                    h.render()
                        .unwrap()
                        .save(format!("{dir}/{tag}-{theme}-{part}.png"))
                        .unwrap();
                }
            };
            h.query_all_by_role_and_label(egui::Role::Button, "Ann")
                .min_by(|a, b| a.rect().width().total_cmp(&b.rect().width()))
                .expect("Ann")
                .click();
            h.run_steps(4);
            save(&mut h, "default");
            for (index, style) in STYLES.into_iter().enumerate() {
                let banner = Banner {
                    style,
                    palette: index as u8 + 1,
                    seed: 42,
                    wild: 70,
                    coarse: 40,
                };
                set_ann(&mut h, Some(banner));
                h.run_steps(2);
                save(&mut h, &format!("{style:?}").to_lowercase());
            }
            // The card stays open while the banner changes.
            assert!(h.query_all_by_label(t!("home.message")).count() >= 1);
        }
    }
}

/// The banner editor (#782): Settings → Profile shows my banner with Edit; the editor
/// changes the style and Save keeps it. Set `RUSTTALK_BANNER_EDITOR_SCREENSHOTS` to a
/// folder to save captures in both themes at desktop and phone size.
#[test]
fn the_banner_editor_picks_a_style_and_saves_it() {
    use crate::banner::Style;
    let dir = std::env::var("RUSTTALK_BANNER_EDITOR_SCREENSHOTS").ok();
    if let Some(dir) = &dir {
        std::fs::create_dir_all(dir).unwrap();
    }
    let themes: &[(&str, bool)] = match dir {
        Some(_) => &[("dark", true), ("light", false)],
        None => &[("dark", true)],
    };
    let sizes: &[(&str, Vec2)] = match dir {
        Some(_) => &[
            ("desktop-1100x700", Vec2::new(1100.0, 700.0)),
            ("phone-390x844", Vec2::new(390.0, 844.0)),
        ],
        None => &[("desktop-1100x700", Vec2::new(1100.0, 700.0))],
    };
    for &(theme, dark) in themes {
        for &(tag, size) in sizes {
            let mut h = demo_window(size, dark);
            h.run_steps(3);
            let save = |h: &mut Harness<'static, Option<Screen>>, part: &str| {
                if let Some(dir) = &dir {
                    h.render()
                        .unwrap()
                        .save(format!("{dir}/{tag}-{theme}-{part}.png"))
                        .unwrap();
                }
            };
            home_mut(&mut h).settings = Some(Tab::Profile);
            h.run_steps(4);
            let edit = || {
                egui_kittest::kittest::by()
                    .role(egui::Role::Button)
                    .label(t!("settings.banner_edit"))
            };
            // Phones open on the list of pages first; the profile is under My account.
            if h.query(edit()).is_none() {
                h.query_all_by_label(t!("settings.my_account"))
                    .next()
                    .expect("My account")
                    .click();
                h.run_steps(4);
            }
            h.get(edit()).scroll_to_me();
            h.run_steps(3);
            save(&mut h, "settings");
            h.get(edit()).click();
            h.run_steps(4);
            // The demo key is random; pick a style its default banner doesn't already use.
            let me = *home_mut(&mut h).identity.certificate.person_id();
            let (style, label) = match crate::banner::Banner::from_key(&me).style {
                Style::Pixels => (Style::Stars, t!("banner.stars")),
                _ => (Style::Pixels, t!("banner.pixels")),
            };
            h.get_by_label(label).click();
            h.run_steps(20);
            save(&mut h, "editor");
            h.get_by_label(t!("banner.save")).click();
            h.run_steps(4);
            let mine = home_mut(&mut h).voice.audio.settings().banner;
            assert!(mine.chosen);
            assert_eq!(mine.banner.style, style);
        }
    }
}

#[test]
fn a_guestbook_load_for_a_server_i_left_is_dropped() {
    let mut h = demo_window(Vec2::new(1100.0, 700.0), true);
    h.run_steps(2);
    let home = home_mut(&mut h);
    let note = crate::net::guestbook::Note {
        writer: [0x31; 32],
        device: [0x41; 32],
        text: "hi".into(),
        written_at: 0,
        approved: true,
        signature: String::new(),
    };
    let gone = url::Url::parse("https://gone.test").unwrap();
    home.guestbook_loaded(gone.clone(), ANN, Some(vec![note.clone()]));
    assert!(!home.guestbooks.holds(&gone));
    let here = home.servers[0].address.clone();
    home.guestbook_loaded(here.clone(), ANN, Some(vec![note]));
    assert!(home.guestbooks.holds(&here));
}

/// Guestbooks (#786): Ann's card opens her guestbook, where I write a note; my own
/// shows notes waiting for me; Settings → Profile picks who may write. Set
/// `RUSTTALK_GUESTBOOK_SCREENSHOTS` to a folder to save captures in both themes at
/// desktop and phone size.
#[test]
fn a_guestbook_opens_from_the_card_and_takes_a_note() {
    use crate::net::guestbook::{Change, Note};
    use rusttalk_core::guestbook::{Mode, State};
    const BO: Id = [0x31; 32];
    const CY: Id = [0x32; 32];
    let dir = std::env::var("RUSTTALK_GUESTBOOK_SCREENSHOTS").ok();
    if let Some(dir) = &dir {
        std::fs::create_dir_all(dir).unwrap();
    }
    let themes: &[(&str, bool)] = match dir {
        Some(_) => &[("dark", true), ("light", false)],
        None => &[("dark", true)],
    };
    let sizes: &[(&str, Vec2)] = match dir {
        Some(_) => &[
            ("desktop-1100x700", Vec2::new(1100.0, 700.0)),
            ("phone-390x844", Vec2::new(390.0, 844.0)),
        ],
        None => &[("desktop-1100x700", Vec2::new(1100.0, 700.0))],
    };
    let now = crate::notify::unix_now();
    let note = |writer: Id, text: &str, ago: i64, approved: bool| Note {
        writer,
        device: writer,
        text: text.into(),
        written_at: now - ago,
        approved,
        signature: String::new(),
    };
    for &(theme, dark) in themes {
        for &(tag, size) in sizes {
            let mut h = demo_window(size, dark);
            h.run_steps(3);
            let save = |h: &mut Harness<'static, Option<Screen>>, part: &str| {
                if let Some(dir) = &dir {
                    h.render()
                        .unwrap()
                        .save(format!("{dir}/{tag}-{theme}-{part}.png"))
                        .unwrap();
                }
            };
            let home = home_mut(&mut h);
            let me = home.servers[0].dir.me;
            let (sent, mut commands) = tokio::sync::mpsc::unbounded_channel();
            for server in &mut home.servers {
                server.commands = sent.clone();
                let mut members = server.dir.members.edit();
                let ann = members.iter().find(|m| m.person == ANN).unwrap().clone();
                for (person, name) in [(BO, "Bo"), (CY, "Cy")] {
                    members.push(Member {
                        person,
                        name: Some(name.into()),
                        ..ann.clone()
                    });
                }
                for member in members.iter_mut() {
                    if member.person == ANN {
                        member.guestbook = Some(State {
                            mode: Mode::Approve,
                            shown: 2,
                            rev: 1,
                        });
                    } else if member.person == me {
                        member.guestbook = Some(State {
                            mode: Mode::Approve,
                            shown: 1,
                            rev: 1,
                        });
                    }
                }
            }
            for index in 0..home.servers.len() {
                let address = home.servers[index].address.clone();
                let anns = vec![
                    note(
                        BO,
                        "Great call yesterday, thanks for the help! 👋",
                        3600,
                        true,
                    ),
                    note(CY, "Welcome to the server 🎉", 86_400 * 3, true),
                ];
                home.guestbook_loaded(address.clone(), ANN, Some(anns));
                let mine = vec![
                    note(CY, "Your talk on Rust async was the best one", 600, false),
                    note(ANN, "Thanks for organising the game night!", 7200, false),
                    note(BO, "Always fun in voice with you", 86_400, true),
                ];
                home.guestbook_loaded(address, me, Some(mine));
            }
            h.run_steps(2);
            h.query_all_by_role_and_label(egui::Role::Button, "Ann")
                .min_by(|a, b| a.rect().width().total_cmp(&b.rect().width()))
                .expect("Ann")
                .click();
            h.run_steps(4);
            save(&mut h, "card");
            let button = t!("guestbook.button", count = 2);
            h.get_by_label(&button).click();
            h.run_steps(4);
            let field = egui_kittest::kittest::by()
                .role(egui::accesskit::Role::TextInput)
                .label(t!("guestbook.write"));
            h.get(field.clone()).focus();
            h.run_steps(2);
            h.get(field).type_text("Loved the playlist last night 🎶");
            h.run_steps(3);
            save(&mut h, "write");
            h.get_by_label(t!("guestbook.save")).click();
            h.run_steps(3);
            let written = std::iter::from_fn(|| commands.try_recv().ok()).find_map(|c| match c {
                Command::Guestbook(owner, Change::Write(text)) => Some((owner, text)),
                _ => None,
            });
            assert_eq!(
                written,
                Some((ANN, "Loved the playlist last night 🎶".to_owned()))
            );

            // My own guestbook: two notes wait for me, one shows.
            let home = home_mut(&mut h);
            home.guestbook_view = None;
            crate::home::guestbook::open(home, 0, me);
            h.run_steps(4);
            save(&mut h, "mine");
            (h.query_all_by_label(t!("guestbook.approve")).next())
                .expect("Approve")
                .click();
            h.run_steps(2);
            let approved = std::iter::from_fn(|| commands.try_recv().ok()).any(
                |c| matches!(c, Command::Guestbook(owner, Change::Approve(..)) if owner == me),
            );
            assert!(approved);
            home_mut(&mut h).guestbook_view = None;

            // Settings → Profile: who may write, and where notes wait.
            home_mut(&mut h).settings = Some(Tab::Profile);
            h.run_steps(4);
            let off = || {
                egui_kittest::kittest::by()
                    .role(egui::Role::RadioButton)
                    .label(t!("settings.guestbook_off"))
            };
            if h.query(off()).is_none() {
                h.query_all_by_label(t!("settings.my_account"))
                    .next()
                    .expect("My account")
                    .click();
                h.run_steps(4);
            }
            h.get(off()).scroll_to_me();
            h.run_steps(3);
            save(&mut h, "settings");
            h.get(off()).click();
            h.run_steps(3);
            let mode = home_mut(&mut h).voice.audio.settings().guestbook_mode;
            assert_eq!(mode, Mode::Off);
        }
    }
}

/// The guestbook window (#786) after review: it stays on its server by address when
/// another goes, a failed load offers Retry, a blocked writer's note is folded but can
/// be deleted, server emoji stay text, and a refused note keeps its draft.
#[test]
fn the_guestbook_window_keeps_its_server_draft_and_folds_blocked_notes() {
    use crate::net::guestbook::{Change, Note};
    use rusttalk_core::guestbook::{Mode, State};
    const BO: Id = [0x31; 32];
    let mut h = demo_window(Vec2::new(1100.0, 700.0), true);
    h.run_steps(3);
    let home = home_mut(&mut h);
    assert!(home.servers.len() > 1);
    let (sent, mut commands) = tokio::sync::mpsc::unbounded_channel();
    let server = &mut home.servers[1];
    server.commands = sent;
    let mut members = server.dir.members.edit();
    let ann = members.iter().find(|m| m.person == ANN).unwrap().clone();
    members.push(Member {
        person: BO,
        name: Some("Bo".into()),
        ..ann
    });
    for member in members.iter_mut().filter(|m| m.person == ANN) {
        member.guestbook = Some(State {
            mode: Mode::Open,
            shown: 1,
            rev: 1,
        });
    }
    drop(members);
    server.dir.emoji.push(crate::server::CustomEmoji {
        id: [0x44; 32],
        name: "partyblob".into(),
        sticker: false,
        pack: [0; 32],
        picture: None,
    });
    let address = server.address.clone();
    home.friends.act(BO, crate::friends::Act::Block, "Bo", 1);
    crate::home::guestbook::open(home, 1, ANN);
    home.guestbook_loaded(address.clone(), ANN, None);
    h.run_steps(3);
    let mut sent = || std::iter::from_fn(|| commands.try_recv().ok()).collect::<Vec<_>>();
    sent();

    // A failed load says so, and Retry asks again, once.
    assert!(h.query_by_label(t!("guestbook.load_failed")).is_some());
    h.get_by_label(t!("guestbook.retry")).click();
    h.run_steps(3);
    let loads = (sent().into_iter())
        .filter(|c| matches!(c, Command::LoadGuestbook(owner) if *owner == ANN))
        .count();
    assert_eq!(loads, 1);

    // Bo's note is folded; Show reveals it, with the server emoji as text.
    let note = Note {
        writer: BO,
        device: BO,
        text: "Buy now :partyblob:".into(),
        written_at: crate::notify::unix_now() - 60,
        approved: true,
        signature: String::new(),
    };
    home_mut(&mut h).guestbook_loaded(address.clone(), ANN, Some(vec![note]));
    h.run_steps(3);
    assert!(h.query_by_label(t!("guestbook.load_failed")).is_none());
    assert!(h.query_by_label(t!("guestbook.blocked")).is_some());
    assert!(h.query_by_label_contains("Buy now").is_none());
    h.get_by_label(t!("home.show_blocked_message")).click();
    h.run_steps(3);
    assert!(h.query_by_label("Buy now :partyblob:").is_some());

    // A refused note keeps its draft; a taken one clears it.
    let field = egui_kittest::kittest::by()
        .role(egui::accesskit::Role::TextInput)
        .label(t!("guestbook.write"));
    h.get(field.clone()).focus();
    h.run_steps(2);
    h.get(field.clone()).type_text("Hello");
    h.run_steps(3);
    h.get_by_label(t!("guestbook.save")).click();
    h.run_steps(3);
    assert!(sent().iter().any(|c| matches!(c, Command::Guestbook(owner, Change::Write(text)) if *owner == ANN && text == "Hello")));
    let view = home_mut(&mut h).guestbook_view.as_mut().unwrap();
    view.written(&address, ANN, false);
    h.run_steps(3);
    assert_eq!(h.get(field.clone()).value().as_deref(), Some("Hello"));

    // The server before it goes: the window stays on Ann's guestbook there.
    let home = home_mut(&mut h);
    home.remove_server(0);
    h.run_steps(3);
    h.get_by_label(t!("guestbook.save")).click();
    h.run_steps(3);
    assert!(
        sent()
            .iter()
            .any(|c| matches!(c, Command::Guestbook(owner, Change::Write(_)) if *owner == ANN))
    );
    home_mut(&mut h)
        .guestbook_view
        .as_mut()
        .unwrap()
        .written(&address, ANN, true);
    h.run_steps(3);
    assert_eq!(h.get(field).value().as_deref(), Some(""));

    // Its own server going closes it.
    let home = home_mut(&mut h);
    let index = home.index(&address).unwrap();
    home.remove_server(index);
    h.run_steps(3);
    assert!(home_mut(&mut h).guestbook_view.is_none());
}

#[test]
fn saving_a_note_while_viewing_as_a_role_doesnt_spin() {
    use rusttalk_core::guestbook::{Mode, State};
    let mut h = demo_window(Vec2::new(1100.0, 700.0), true);
    h.run_steps(3);
    let home = home_mut(&mut h);
    let server = &mut home.servers[0];
    for member in (server.dir.members.edit().iter_mut()).filter(|m| m.person == ANN) {
        member.guestbook = Some(State {
            mode: Mode::Open,
            shown: 0,
            rev: 1,
        });
    }
    crate::home::view_as::show_as(server, Vec::new());
    let address = server.address.clone();
    crate::home::guestbook::open(home, 0, ANN);
    home.guestbook_loaded(address, ANN, Some(Vec::new()));
    h.run_steps(3);
    let field = egui_kittest::kittest::by()
        .role(egui::accesskit::Role::TextInput)
        .label(t!("guestbook.write"));
    h.get(field.clone()).focus();
    h.run_steps(2);
    h.get(field.clone()).type_text("Hello");
    h.run_steps(3);
    h.get_by_label(t!("guestbook.save")).click();
    h.run_steps(3);
    let view = home_mut(&mut h).guestbook_view.as_ref().unwrap();
    assert!(!view.sending(), "nothing went, so nothing is on its way");
    assert_eq!(h.get(field).value().as_deref(), Some("Hello"));
}

/// Moderators remove notes from someone else's guestbook (#786); members can't. Set
/// `RUSTTALK_GUESTBOOK_MOD_SCREENSHOTS` to a folder to save captures in both themes
/// at desktop and phone size.
#[test]
fn moderators_remove_notes_from_a_guestbook() {
    use crate::net::guestbook::{Change, Note};
    use rusttalk_core::guestbook::{Mode, State};
    const BO: Id = [0x31; 32];
    let dir = std::env::var("RUSTTALK_GUESTBOOK_MOD_SCREENSHOTS").ok();
    if let Some(dir) = &dir {
        std::fs::create_dir_all(dir).unwrap();
    }
    let themes: &[(&str, bool)] = match dir {
        Some(_) => &[("dark", true), ("light", false)],
        None => &[("dark", true)],
    };
    let sizes: &[(&str, Vec2)] = match dir {
        Some(_) => &[
            ("desktop-1100x700", Vec2::new(1100.0, 700.0)),
            ("phone-390x844", Vec2::new(390.0, 844.0)),
        ],
        None => &[("desktop-1100x700", Vec2::new(1100.0, 700.0))],
    };
    for &(theme, dark) in themes {
        for &(tag, size) in sizes {
            for moderator in [false, true] {
                let mut h = demo_window(size, dark);
                h.run_steps(3);
                let home = home_mut(&mut h);
                let (sent, mut commands) = tokio::sync::mpsc::unbounded_channel();
                let server = &mut home.servers[0];
                server.commands = sent;
                server.dir.perms.delete_messages = moderator;
                let mut members = server.dir.members.edit();
                let ann = members.iter().find(|m| m.person == ANN).unwrap().clone();
                members.push(Member {
                    person: BO,
                    name: Some("Bo".into()),
                    ..ann
                });
                for member in members.iter_mut().filter(|m| m.person == ANN) {
                    member.guestbook = Some(State {
                        mode: Mode::Open,
                        shown: 1,
                        rev: 1,
                    });
                }
                drop(members);
                let address = server.address.clone();
                let note = Note {
                    writer: BO,
                    device: BO,
                    text: "Buy cheap followers here".into(),
                    written_at: crate::notify::unix_now() - 600,
                    approved: true,
                    signature: String::new(),
                };
                home.guestbook_loaded(address, ANN, Some(vec![note]));
                crate::home::guestbook::open(home, 0, ANN);
                h.run_steps(4);
                let remove = h.query_all_by_label(t!("guestbook.remove")).next();
                assert_eq!(remove.is_some(), moderator);
                if !moderator {
                    continue;
                }
                if let Some(dir) = &dir {
                    h.render()
                        .unwrap()
                        .save(format!("{dir}/{tag}-{theme}-moderator.png"))
                        .unwrap();
                }
                (h.query_all_by_label(t!("guestbook.remove")).next())
                    .expect("Remove")
                    .click();
                h.run_steps(2);
                let removed = std::iter::from_fn(|| commands.try_recv().ok()).any(|c| {
                    matches!(c, Command::Guestbook(owner, Change::Remove(writer)) if owner == ANN && writer == BO)
                });
                assert!(removed);
            }
        }
    }
}

/// Banner pictures (#813): only servers that store them hear of one, and a device that
/// didn't pick it takes the file from a server that shows it to upload it elsewhere.
#[test]
fn a_banner_picture_reaches_the_servers_that_store_them() {
    use sha2::{Digest, Sha256};
    let mut h = demo_window(Vec2::new(1100.0, 700.0), true);
    h.run_steps(3);
    let home = home_mut(&mut h);
    let mut channels = Vec::new();
    for (index, stores) in [(0, true), (1, false)] {
        let (sent, commands) = tokio::sync::mpsc::unbounded_channel();
        let server = &mut home.servers[index];
        server.commands = sent;
        server.dir.banner_pictures = stores;
        channels.push(commands);
    }
    let pictures = |commands: &mut tokio::sync::mpsc::UnboundedReceiver<Command>| {
        (std::iter::from_fn(|| commands.try_recv().ok()))
            .filter_map(|c| match c {
                Command::SetBannerPicture(bytes) => Some(bytes.map(|b| b.to_vec())),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let photo = RgbaImage::from_pixel(1200, 600, Rgba([30, 90, 160, 255]));
    let file = crate::crop::banner(&photo, &[], 0.5).unwrap();
    home.set_banner_picture(Some(file.clone()));
    assert_eq!(pictures(&mut channels[0]), [Some(file.clone())]);
    assert!(pictures(&mut channels[1]).is_empty());
    let digest: [u8; 32] = Sha256::digest(&file).into();
    assert_eq!(home.voice.audio.settings().banner.picture, Some(digest));

    // Another device: it never had the file, but the first server shows it to me.
    home.banner_picture = None;
    let shown = crate::net::banner_picture(&file).unwrap();
    let me = home.servers[0].dir.me;
    for member in home.servers[0].dir.members.edit().iter_mut() {
        if member.person == me {
            member.banner_picture = BannerPicture::Shown(shown.clone());
        }
    }
    // The second server learns to store them and still shows none.
    home.servers[1].dir.banner_pictures = true;
    let mut settings = home.voice.audio.settings();
    let second = home.servers[1].address.to_string();
    settings
        .profile_pending
        .banner_picture
        .insert(second, Some(digest));
    home.voice.audio.set_settings(settings);
    home.profile_loaded(1);
    assert_eq!(pictures(&mut channels[1]), [Some(file)]);
    // The first already shows it: nothing to send, and nothing left pending.
    home.profile_loaded(0);
    assert!(pictures(&mut channels[0]).is_empty());
    let address = home.servers[0].address.to_string();
    assert!(!(home.voice.audio.settings().profile_pending.banner_picture).contains_key(&address));

    // Still to upload to a server that lists one it hasn't loaded: it loads that one to
    // compare, and waits (#825).
    let me = home.servers[1].dir.me;
    for member in home.servers[1].dir.members.edit().iter_mut() {
        if member.person == me {
            member.banner_picture = BannerPicture::Loading([0xb1; 32]);
        }
    }
    let mut settings = home.voice.audio.settings();
    let second = home.servers[1].address.to_string();
    (settings.profile_pending.banner_picture).insert(second, Some(digest));
    home.voice.audio.set_settings(settings);
    home.profile_loaded(1);
    let sent: Vec<_> = std::iter::from_fn(|| channels[1].try_recv().ok()).collect();
    assert!(matches!(sent[..], [Command::LoadBannerPicture([0xb1, ..])]));
}

/// Banner pictures load only when something shows them (#825): the directory alone asks
/// for none; a card asks for its member's once, by click or by touch, and Settings asks
/// for mine.
#[test]
fn banner_pictures_load_only_when_a_card_or_settings_shows_them() {
    const ANNS: [u8; 32] = [0xa1; 32];
    const MINE: [u8; 32] = [0xa2; 32];
    for size in [Vec2::new(1100.0, 700.0), Vec2::new(390.0, 844.0)] {
        let mut h = demo_window(size, true);
        let home = home_mut(&mut h);
        home.layout.list = false;
        let mut settings = home.voice.audio.settings();
        settings.banner.picture = Some([0xa3; 32]);
        home.voice.audio.set_settings(settings);
        let mut channels = Vec::new();
        for server in &mut home.servers {
            let (sent, commands) = tokio::sync::mpsc::unbounded_channel();
            server.commands = sent;
            let me = server.dir.me;
            for member in server.dir.members.edit().iter_mut() {
                if member.person == me {
                    member.banner_picture = BannerPicture::Loading(MINE);
                } else if member.name.as_deref() == Some("Ann") {
                    member.banner_picture = BannerPicture::Loading(ANNS);
                }
            }
            channels.push(commands);
        }
        let mut asked = || {
            (channels.iter_mut())
                .flat_map(|commands| std::iter::from_fn(|| commands.try_recv().ok()))
                .filter_map(|command| match command {
                    Command::LoadBannerPicture(key) => Some(key),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        h.run_steps(4);
        assert!(asked().is_empty(), "the directory alone loads no banner");

        let phone = home_mut(&mut h).layout.phone;
        let open_ann = |h: &mut Harness<'static, Option<Screen>>| {
            let ann = (h.query_all_by_role_and_label(egui::Role::Button, "Ann"))
                .min_by(|a, b| a.rect().width().total_cmp(&b.rect().width()))
                .expect("Ann");
            if phone {
                let at = ann.rect().center();
                super::touch::finger(h, TouchPhase::Start, at);
                super::touch::finger(h, TouchPhase::End, at);
            } else {
                ann.click();
            }
            h.run_steps(4);
            h.get_by_label(&t!("person.more", name = "Ann"));
        };
        open_ann(&mut h);
        assert_eq!(asked(), [ANNS], "her card loads her banner, once");
        h.key_press(Key::Escape);
        h.run_steps(3);
        open_ann(&mut h);
        assert!(asked().is_empty(), "a card shown again doesn't ask again");
        h.key_press(Key::Escape);
        h.run_steps(3);

        home_mut(&mut h).settings = Some(Tab::Profile);
        h.run_steps(4);
        if h.query_by_label(t!("settings.banner_edit")).is_none() {
            h.query_all_by_label(t!("settings.my_account"))
                .next()
                .expect("My account")
                .click();
            h.run_steps(4);
        }
        h.get_by_label(t!("settings.banner_edit"));
        let mine = asked();
        assert!(!mine.is_empty() && mine.iter().all(|key| *key == MINE));
        assert!(
            mine.len() <= home_mut(&mut h).servers.len(),
            "each server once"
        );
    }
}

/// A photo-like picture to upload as a banner: sky, sea and a sun.
fn banner_photo() -> RgbaImage {
    RgbaImage::from_fn(1600, 1200, |x, y| {
        let (fx, fy) = (x as f32 / 1600.0, y as f32 / 1200.0);
        let sun = ((x as f32 - 1120.0).powi(2) + (y as f32 - 420.0).powi(2)).sqrt() < 110.0;
        if sun {
            Rgba([255, 214, 120, 255])
        } else if fy > 0.55 {
            Rgba([
                20,
                (70.0 + 60.0 * fx) as u8,
                (120.0 + 80.0 * (1.0 - fy)) as u8,
                255,
            ])
        } else {
            Rgba([
                (240.0 - 120.0 * fy) as u8,
                (150.0 + 60.0 * fy) as u8,
                (200.0 + 40.0 * fy) as u8,
                255,
            ])
        }
    })
}

/// Banner pictures (#813): the editor takes a picked picture, moves its strip and
/// uploads exactly the banner size; cards then show it, and Remove takes it away. Set
/// `RUSTTALK_BANNER_PICTURE_SCREENSHOTS` to a folder to save captures in both themes at
/// desktop and phone size.
#[test]
fn the_banner_editor_uploads_shows_and_removes_a_picture() {
    use rusttalk_core::client::decode_banner_picture;
    use sha2::{Digest, Sha256};
    let dir = std::env::var("RUSTTALK_BANNER_PICTURE_SCREENSHOTS").ok();
    if let Some(dir) = &dir {
        std::fs::create_dir_all(dir).unwrap();
    }
    let themes: &[(&str, bool)] = match dir {
        Some(_) => &[("dark", true), ("light", false)],
        None => &[("dark", true)],
    };
    let sizes: &[(&str, Vec2)] = match dir {
        Some(_) => &[
            ("desktop-1100x700", Vec2::new(1100.0, 700.0)),
            ("phone-390x844", Vec2::new(390.0, 844.0)),
        ],
        None => &[("desktop-1100x700", Vec2::new(1100.0, 700.0))],
    };
    for &(theme, dark) in themes {
        for &(tag, size) in sizes {
            let mut h = demo_window(size, dark);
            h.run_steps(3);
            let save = |h: &mut Harness<'static, Option<Screen>>, part: &str| {
                if let Some(dir) = &dir {
                    h.render()
                        .unwrap()
                        .save(format!("{dir}/{tag}-{theme}-{part}.png"))
                        .unwrap();
                }
            };
            let home = home_mut(&mut h);
            let (sent, mut commands) = tokio::sync::mpsc::unbounded_channel();
            for server in &mut home.servers {
                server.dir.banner_pictures = true;
                server.commands = sent.clone();
            }
            let mut uploads = || {
                (std::iter::from_fn(|| commands.try_recv().ok()))
                    .filter_map(|c| match c {
                        Command::SetBannerPicture(bytes) => Some(bytes.map(|b| b.to_vec())),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            let open_editor = |h: &mut Harness<'static, Option<Screen>>| {
                home_mut(h).settings = Some(Tab::Profile);
                h.run_steps(4);
                let edit = || {
                    egui_kittest::kittest::by()
                        .role(egui::Role::Button)
                        .label(t!("settings.banner_edit"))
                };
                if h.query(edit()).is_none() {
                    h.query_all_by_label(t!("settings.my_account"))
                        .next()
                        .expect("My account")
                        .click();
                    h.run_steps(4);
                }
                h.get(edit()).scroll_to_me();
                h.run_steps(3);
                h.get(edit()).click();
                h.run_steps(4);
            };
            // Ann's card shows her picture once a server has it.
            let file = crate::crop::banner(&banner_photo(), &[], 0.3).unwrap();
            let picture = crate::net::banner_picture(&file).unwrap();
            for server in &mut home_mut(&mut h).servers {
                for member in server.dir.members.edit().iter_mut() {
                    if member.name.as_deref() == Some("Ann") {
                        member.banner_picture = BannerPicture::Shown(picture.clone());
                    }
                }
            }
            h.run_steps(2);
            h.query_all_by_role_and_label(egui::Role::Button, "Ann")
                .min_by(|a, b| a.rect().width().total_cmp(&b.rect().width()))
                .expect("Ann")
                .click();
            h.run_steps(4);
            save(&mut h, "card");
            h.key_press(egui::Key::Escape);
            h.run_steps(3);
            // Moderators above Ann can remove it from her menu.
            for server in &mut home_mut(&mut h).servers {
                server.dir.perms.delete_messages = true;
                server.dir.perms.rank = 1000;
            }
            h.run_steps(2);
            h.query_all_by_role_and_label(egui::Role::Button, "Ann")
                .min_by(|a, b| a.rect().width().total_cmp(&b.rect().width()))
                .expect("Ann")
                .click_secondary();
            h.run_steps(4);
            assert!(h.query_by_label(t!("banner.remove_theirs")).is_some());
            save(&mut h, "moderate");
            h.key_press(egui::Key::Escape);
            h.run_steps(3);

            // Settings → Profile previews mine.
            let home = home_mut(&mut h);
            home.banner_picture = Some(picture.clone());
            let mut settings = home.voice.audio.settings();
            settings.banner.picture = Some(picture.key);
            home.voice.audio.set_settings(settings);
            open_editor(&mut h);
            h.get_by_label(t!("common.cancel")).click();
            h.run_steps(3);
            save(&mut h, "settings");

            // The editor takes a picked photo, moves it and uploads the banner size.
            h.get(
                egui_kittest::kittest::by()
                    .role(egui::Role::Button)
                    .label(t!("settings.banner_edit")),
            )
            .click();
            h.run_steps(4);
            crate::home::banner_editor::picked(home_mut(&mut h), banner_photo(), Vec::new());
            h.run_steps(4);
            // A 4:3 photo moves top to bottom.
            assert!(h.query_all_by_label(t!("banner.position")).next().is_some());
            save(&mut h, "editor");
            h.get_by_label(t!("banner.save")).click();
            h.run_steps(1);
            let sent = uploads();
            let file = sent
                .iter()
                .find_map(|bytes| bytes.clone())
                .expect("the picture goes to the servers");
            assert!(decode_banner_picture(&file).is_ok());
            let digest: [u8; 32] = Sha256::digest(&file).into();
            assert_eq!(
                home_mut(&mut h).voice.audio.settings().banner.picture,
                Some(digest)
            );
            assert_eq!(
                home_mut(&mut h).my_banner_picture().map(|p| p.key),
                Some(digest)
            );
            h.run_steps(3);

            // Remove picture, Save: the drawn banner is back.
            open_editor(&mut h);
            h.get_by_label(t!("banner.remove_picture")).click();
            h.run_steps(3);
            assert!(h.query_all_by_label(t!("banner.style")).next().is_some());
            h.get_by_label(t!("banner.save")).click();
            h.run_steps(2);
            assert_eq!(home_mut(&mut h).voice.audio.settings().banner.picture, None);
            assert!(home_mut(&mut h).my_banner_picture().is_none());
        }
    }
}

/// A short animation for an animated banner (#822): a sun moving across a sky.
fn banner_animation() -> Vec<image::Frame> {
    (0..8u32)
        .map(|step| {
            let image = RgbaImage::from_fn(640, 360, |x, y| {
                let (sx, sy) = (120.0 + 50.0 * step as f32, 150.0);
                let sun = ((x as f32 - sx).powi(2) + (y as f32 - sy).powi(2)).sqrt() < 46.0;
                if sun {
                    Rgba([255, 214, 120, 255])
                } else {
                    let fy = y as f32 / 360.0;
                    Rgba([
                        (200.0 - 120.0 * fy) as u8,
                        120,
                        (230.0 - 60.0 * fy) as u8,
                        255,
                    ])
                }
            });
            image::Frame::from_parts(image, 0, 0, image::Delay::from_numer_denom_ms(80, 1))
        })
        .collect()
}

/// An animated banner (#822) is encoded off the UI thread after Save and goes out as a
/// 4:1 GIF; Remove right after drops one still encoding. Set
/// `RUSTTALK_BANNER_PICTURE_SCREENSHOTS` to capture the editor in both themes.
#[test]
fn an_animated_banner_encodes_in_the_background_and_goes_out_as_a_gif() {
    use rusttalk_core::client::decode_banner_picture;
    use sha2::{Digest, Sha256};
    let dir = std::env::var("RUSTTALK_BANNER_PICTURE_SCREENSHOTS").ok();
    let shots: &[(&str, bool, Vec2)] = match dir {
        Some(_) => &[
            ("desktop-1100x700-dark", true, Vec2::new(1100.0, 700.0)),
            ("desktop-1100x700-light", false, Vec2::new(1100.0, 700.0)),
            ("phone-390x844-dark", true, Vec2::new(390.0, 844.0)),
            ("phone-390x844-light", false, Vec2::new(390.0, 844.0)),
        ],
        None => &[("desktop-1100x700-dark", true, Vec2::new(1100.0, 700.0))],
    };
    for &(tag, dark, size) in shots {
        let mut h = demo_window(size, dark);
        h.run_steps(3);
        let (sent, mut commands) = tokio::sync::mpsc::unbounded_channel();
        for server in &mut home_mut(&mut h).servers {
            server.dir.banner_pictures = true;
            server.commands = sent.clone();
        }
        let mut uploads = || {
            (std::iter::from_fn(|| commands.try_recv().ok()))
                .filter_map(|c| match c {
                    Command::SetBannerPicture(bytes) => Some(bytes.map(|b| b.to_vec())),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let open_editor = |h: &mut Harness<'static, Option<Screen>>| {
            home_mut(h).settings = Some(Tab::Profile);
            h.run_steps(4);
            let edit = || {
                egui_kittest::kittest::by()
                    .role(egui::Role::Button)
                    .label(t!("settings.banner_edit"))
            };
            if h.query(edit()).is_none() {
                h.query_all_by_label(t!("settings.my_account"))
                    .next()
                    .expect("My account")
                    .click();
                h.run_steps(4);
            }
            h.get(edit()).scroll_to_me();
            h.run_steps(3);
            h.get(edit()).click();
            h.run_steps(4);
        };
        let frames = banner_animation();
        open_editor(&mut h);
        let first = frames[0].buffer().clone();
        crate::home::banner_editor::picked(home_mut(&mut h), first.clone(), frames.clone());
        h.run_steps(4);
        if let Some(dir) = &dir {
            std::fs::create_dir_all(dir).unwrap();
            let file = format!("{dir}/{tag}-editor-animated.png");
            h.render().unwrap().save(file).unwrap();
        }
        h.get_by_label(t!("banner.save")).click();
        h.run_steps(1);
        // The demo's settings sync drops every server: keep them out of its way while
        // the picture still encodes, as the real app keeps them.
        let home = home_mut(&mut h);
        let kept = std::mem::take(&mut home.servers);
        let view = std::mem::replace(&mut home.view, View::Direct(None));
        h.run_steps(3);
        let home = home_mut(&mut h);
        assert!(home.banner_encoding.is_some(), "still encoding");
        (home.servers, home.view) = (kept, view);
        let mut file = None;
        for _ in 0..1500 {
            file = uploads().into_iter().flatten().next();
            if file.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
            h.run_steps(1);
        }
        let file = file.expect("the animated picture goes to the servers");
        assert_eq!(image::guess_format(&file).unwrap(), image::ImageFormat::Gif);
        let decoded = decode_banner_picture(&file).unwrap();
        assert!(decoded.len() > 1);
        let (width, height) = decoded[0].buffer().dimensions();
        assert_eq!(width, 4 * height);
        let digest: [u8; 32] = Sha256::digest(&file).into();
        assert_eq!(
            home_mut(&mut h).voice.audio.settings().banner.picture,
            Some(digest)
        );
        assert_eq!(
            home_mut(&mut h).my_banner_picture().map(|p| p.key),
            Some(digest)
        );

        // Save another, Remove at once: the one still encoding never comes back.
        open_editor(&mut h);
        crate::home::banner_editor::picked(home_mut(&mut h), first, frames);
        h.run_steps(2);
        h.get_by_label(t!("banner.save")).click();
        h.run_steps(1);
        open_editor(&mut h);
        h.get_by_label(t!("banner.remove_picture")).click();
        h.run_steps(4);
        h.get_by_label(t!("banner.save")).click();
        for _ in 0..50 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            h.run_steps(1);
        }
        assert!(home_mut(&mut h).banner_encoding.is_none());
        assert!(uploads().iter().all(Option::is_none));
        assert_eq!(home_mut(&mut h).voice.audio.settings().banner.picture, None);
        assert!(home_mut(&mut h).my_banner_picture().is_none());
    }
}
