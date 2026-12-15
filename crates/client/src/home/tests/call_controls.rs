//! Phones get the call's controls in the call view, with the chat hidden at first
//! (#513); tablets and desktops keep them in the sidebar's voice panel.

use super::*;
use crate::server::{Call, CallState, Peer, Stats};
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};

type Screen = (Home, crate::update::Updater, crate::keystore::Keystore);

/// Rest the pointer on the call, where its floating header and buttons show.
fn hover_call(h: &mut Harness<'_, Option<Screen>>, size: Vec2) {
    h.hover_at(egui::pos2(size.x * 0.7, 160.0));
    h.run_steps(4);
}

fn in_call(dark: bool, size: Vec2, data: &std::path::Path) -> Harness<'static, Option<Screen>> {
    let (mut base, _sent) = files_harness(dark);
    let mut home = base.state_mut().take().unwrap();
    home.view = View::Server(0);
    home.layout.list = false;
    home.servers[0].open = Some(PROJECTS);
    home.servers[0].dir.categories[0].channels[0].voice = true;
    home.find.opened = false;
    home.voice.call = Some(Call {
        server: home.servers[0].address.clone(),
        channel: PROJECTS,
        state: CallState::Connected,
        stats: Stats::default(),
        can_talk: true,
        can_share_video: true,
    });
    let peer = |person| Peer {
        person,
        connecting: false,
        unknown: false,
        status: Default::default(),
        apps: vec![],
        camera: None,
        terminal: None,
        diagram: None,
        screens: vec![],
    };
    home.servers[0]
        .voice
        .insert(PROJECTS, vec![peer(ME), peer(ANN)]);
    let mut prefs = home.notify.prefs().clone();
    prefs.desktop = false;
    home.notify.set_prefs(prefs);
    let mut settings = home.voice.audio.settings();
    settings.set_appearance(ui::Appearance {
        mode: if dark {
            ui::Mode::Dark
        } else {
            ui::Mode::Light
        },
        ..Default::default()
    });
    home.voice.audio.set_settings(settings);
    let mut h = Harness::builder().with_size(size).build_ui_state(
        |ui, screen: &mut Option<Screen>| {
            if let Some((home, updates, keys)) = screen {
                show(ui, home, updates, keys);
            }
        },
        None,
    );
    ui::install(&h.ctx);
    *h.state_mut() = Some((
        home,
        crate::update::Updater::new(data),
        crate::keystore::without_keychain(data),
    ));
    h.run_steps(4);
    h
}

fn home<'a>(h: &'a Harness<'_, Option<Screen>>) -> &'a Home {
    &h.state().as_ref().unwrap().0
}

fn capture(h: &mut Harness<'_, Option<Screen>>, size: Vec2, dark: bool, state: &str) {
    if let Ok(dir) = std::env::var("RUSTTALK_CALL_CONTROLS_SCREENSHOTS") {
        std::fs::create_dir_all(&dir).unwrap();
        let theme = if dark { "dark" } else { "light" };
        let name = format!("{dir}/{}x{}-{theme}-{state}.png", size.x, size.y);
        h.render().unwrap().save(name).unwrap();
    }
}

#[test]
fn shared_apps_show_under_their_sharer_with_bars_and_volume() {
    let data = tempfile::tempdir().unwrap();
    for (size, dark) in [Vec2::new(390.0, 844.0), Vec2::new(1100.0, 700.0)]
        .into_iter()
        .flat_map(|size| [(size, true), (size, false)])
    {
        let mut h = in_call(dark, size, data.path());
        let home = &mut h.state_mut().as_mut().unwrap().0;
        home.layout.list = true;
        let sid = |s: &str| s.to_owned().try_into().unwrap();
        home.servers[0].voice.get_mut(&PROJECTS).unwrap()[1].apps = vec![
            (sid("TR_a"), "Spotify".into()),
            (sid("TR_b"), "YouTube Music".into()),
        ];
        let audio = &home.voice.audio;
        audio.set_listening("TR_a", true);
        audio.play_app_for_test("TR_a", (ANN, Some("Spotify".into())), -18.0);
        h.run_steps(4);
        let label = |name| format!("{}: {name}", t!("call.listen"));
        let row = h.get_by_label(&label("Spotify")).rect();
        assert!(row.right() <= size.x, "fits the window");
        assert!(h.query_by_label(&label("YouTube Music")).is_some());
        assert!(
            h.query_by_label(&format!("{}: Spotify", t!("call.volume")))
                .is_some()
        );
        capture(&mut h, size, dark, "shared-apps");
    }
}

#[test]
fn phones_show_call_controls_and_hide_the_chat_at_first() {
    let data = tempfile::tempdir().unwrap();
    for dark in [true, false] {
        let size = Vec2::new(390.0, 844.0);
        let mut h = in_call(dark, size, data.path());
        assert!(home(&h).layout.phone);
        // One mic and one leave button: the call view's, the sidebar is hidden.
        let mute = h.get_by_label(t!("call.mute")).rect();
        let leave = h.get_by_label(t!("call.leave")).rect();
        assert!(mute.height() >= ui::TOUCH_TARGET && leave.height() >= ui::TOUCH_TARGET);
        assert!(leave.bottom() > size.y - 40.0 && leave.right() <= size.x);
        assert!((mute.center().y - leave.center().y).abs() < 1.0, "one row");
        assert!(h.query_by_label(t!("call.deafen")).is_some());
        // The chat starts hidden; the desktop choice is left alone.
        assert!(h.query_by_label(t!("layout.show_chat")).is_some());
        assert!(home(&h).layout.call_split().chat_hidden);
        assert!(!home(&h).layout.split.chat_hidden);
        capture(&mut h, size, dark, "call");

        h.get_by_label(t!("call.mute")).click();
        h.run_steps(2);
        assert!(home(&h).voice.audio.muted());
        assert!(h.query_by_label(t!("call.unmute")).is_some());

        h.get_by_label(t!("layout.show_chat")).click();
        h.run_steps(3);
        assert!(!home(&h).layout.call_split().chat_hidden);
        assert!(h.query_by_label(t!("layout.hide_chat")).is_some());
        // The controls stay below the call and its chat.
        let leave = h.get_by_label(t!("call.leave")).rect();
        assert!(leave.bottom() > size.y - 40.0);
        capture(&mut h, size, dark, "chat");

        h.get_by_label(t!("call.leave")).click();
        h.run_steps(2);
        assert!(home(&h).voice.call.is_none());
    }
}

#[test]
fn tablets_and_desktops_keep_controls_in_the_sidebar() {
    let data = tempfile::tempdir().unwrap();
    for dark in [true, false] {
        for size in [Vec2::new(820.0, 1180.0), Vec2::new(1100.0, 700.0)] {
            let mut h = in_call(dark, size, data.path());
            assert!(!home(&h).layout.phone);
            // The chat shows beside the call as before, and the only leave button is
            // the voice panel's in the sidebar.
            assert!(!home(&h).layout.call_split().chat_hidden);
            hover_call(&mut h, size);
            assert!(h.query_by_label(t!("layout.hide_chat")).is_some());
            let leave = h.get_by_label(t!("call.leave")).rect();
            let sidebar = RAIL_WIDTH + home(&h).layout.channels;
            assert!(leave.right() <= sidebar, "{size:?}: {leave:?}");
            assert!(leave.height() < ui::TOUCH_TARGET);
            capture(&mut h, size, dark, "call");
            // A right-click on mic, sound or camera lists the devices to pick from.
            for (button, item) in [
                (t!("call.mute"), t!("common.system_default")),
                (t!("call.deafen"), t!("common.system_default")),
                (t!("call.camera_on"), t!("camera.first")),
                (t!("call.share_screen"), t!("call.quality")),
            ] {
                h.get_by_label(button).click_secondary();
                h.run_steps(2);
                assert!(h.query_by_label(item).is_some(), "{button}");
                capture(&mut h, size, dark, &format!("right-click-{button}"));
                h.key_press(egui::Key::Escape);
                h.run_steps(2);
                assert!(h.query_by_label(item).is_none(), "{button}");
            }
        }
    }
}

/// `item`, in a menu just opened from `button`, sits right above the button and lines
/// up with its left or right edge, or its middle where neither fits, inside the window.
fn above(h: &Harness<'_, Option<Screen>>, button: egui::Rect, item: &str, size: Vec2) {
    let rect = h.get_by_label(item).rect();
    assert!(
        rect.bottom() <= button.top(),
        "{item}: {rect:?} over {button:?}"
    );
    let lined_up = (rect.left() - button.left()).abs() < 16.0
        || (rect.right() - button.right()).abs() < 16.0
        || (rect.center().x - button.center().x).abs() < 16.0;
    assert!(lined_up, "{item}: {rect:?} at {button:?}");
    assert!(rect.min.x >= 0.0 && rect.max.x <= size.x && rect.min.y >= 0.0);
}

/// Right-click menus of the call's buttons and the gear open right above their button,
/// like Discord's; the gear's lists the Settings pages.
#[test]
fn call_bar_menus_open_at_their_buttons() {
    let data = tempfile::tempdir().unwrap();
    for dark in [true, false] {
        for size in [Vec2::new(820.0, 1180.0), Vec2::new(1100.0, 700.0)] {
            let mut h = in_call(dark, size, data.path());
            for (button, item) in [
                (t!("call.mute"), t!("common.system_default")),
                (t!("call.deafen"), t!("common.system_default")),
                (t!("call.camera_on"), t!("camera.first")),
                (t!("call.share_screen"), t!("call.show_cursor")),
            ] {
                let rect = h.get_by_label(button).rect();
                h.get_by_label(button).click_secondary();
                h.run_steps(3);
                above(&h, rect, item, size);
                h.key_press(egui::Key::Escape);
                h.run_steps(2);
            }
            let more = h.get_by_label(t!("call.more")).rect();
            h.get_by_label(t!("call.more")).click();
            h.run_steps(3);
            above(&h, more, t!("diagram.start"), size);
            h.key_press(egui::Key::Escape);
            h.run_steps(2);

            // The gear: a click still opens Settings, a right-click its pages.
            let gear = h.get_by_label(t!("settings.title")).rect();
            h.get_by_label(t!("settings.title")).click_secondary();
            h.run_steps(3);
            for page in [
                t!("settings.my_account"),
                t!("settings.appearance"),
                t!("settings.about"),
            ] {
                assert!(h.query_by_label(page).is_some(), "{page}");
            }
            above(&h, gear, t!("settings.about"), size);
            capture(&mut h, size, dark, "gear-menu");
            h.get_by_label(t!("settings.voice")).click();
            h.run_steps(2);
            assert!(home(&h).settings == Some(Tab::Voice));
        }
    }
}

/// In a window too low for all of Settings' pages, the gear's menu stays inside it
/// and scrolls.
#[test]
fn gear_menu_fits_a_short_window() {
    let data = tempfile::tempdir().unwrap();
    for dark in [true, false] {
        let size = Vec2::new(844.0, 390.0);
        let mut h = in_call(dark, size, data.path());
        h.get_by_label(t!("settings.title")).click_secondary();
        h.run_steps(3);
        let first = h.get_by_label(t!("settings.my_account")).rect();
        assert!(first.min.y >= 0.0 && first.max.x <= size.x, "{first:?}");
        capture(&mut h, size, dark, "gear-menu-short");
        h.get_by_label(t!("settings.about")).scroll_to_me();
        h.run_steps(3);
        let last = h.get_by_label(t!("settings.about")).rect();
        assert!(last.max.y <= size.y, "{last:?}");
        h.get_by_label(t!("settings.about")).click();
        h.run_steps(2);
        assert!(home(&h).settings == Some(Tab::About));
    }
}

/// While sharing, the screen button's menu changes the running share's quality: it
/// starts again with the new choice, which is kept for later shares.
#[test]
fn share_settings_change_while_sharing() {
    use crate::call::Sharing;
    let Some(target) = crate::screen::targets()
        .ok()
        .and_then(|t| t.into_iter().next())
    else {
        return;
    };
    let data = tempfile::tempdir().unwrap();
    for dark in [true, false] {
        for size in [Vec2::new(390.0, 844.0), Vec2::new(1100.0, 700.0)] {
            let mut h = in_call(dark, size, data.path());
            let voice = &mut h.state_mut().as_mut().unwrap().0.voice;
            let options = crate::screen::Options::default();
            crate::call::note_shared_screen(voice, &target, options, true);
            voice.sharing = Sharing::On;
            h.run_steps(3);
            let button = h.get_by_label(t!("call.stop_sharing")).rect();
            h.get_by_label(t!("call.stop_sharing")).click_secondary();
            h.run_steps(3);
            for item in [
                t!("call.change_my_share"),
                t!("call.quality"),
                t!("call.frame_rate"),
                t!("call.show_cursor"),
                t!("call.stream_sound"),
            ] {
                above(&h, button, item, size);
            }
            h.get_by_label(t!("call.quality")).hover();
            h.run_steps(3);
            capture(&mut h, size, dark, "share-menu");
            h.get_by_label("720p").click();
            h.run_steps(3);
            let voice = &home(&h).voice;
            assert!(voice.sharing == Sharing::Starting, "started again");
            assert_eq!(voice.screen_options().max_height, Some(720));
            assert_eq!(voice.audio.settings().screen_height, Some(720));
            assert!(h.query_by_label(t!("call.change_my_share")).is_none());
        }
    }
}

/// Our camera on, as a phone's camera that can do what `controls` says.
fn camera_on(h: &mut Harness<'_, Option<Screen>>, controls: crate::camera::Controls) {
    let ctx = h.ctx.clone();
    let home = &mut h.state_mut().as_mut().unwrap().0;
    let me = home.servers[0].dir.me;
    for peer in home.servers[0].voice.get_mut(&PROJECTS).unwrap() {
        if peer.person == me {
            peer.camera = Some("my camera".into());
        }
    }
    // A stand-in picture, lighter on the left so the mirrored self view shows.
    let mut pixels = egui::ColorImage::filled([160, 120], egui::Color32::from_rgb(40, 60, 90));
    for y in 0..120 {
        for x in 0..60 {
            pixels[(x, y)] = egui::Color32::from_rgb(200, 170, 120);
        }
    }
    let camera = &mut home.voice.camera;
    camera.fake_picture(ctx.load_texture("fake camera", pixels, Default::default()));
    camera.fake = Some(controls);
    camera.on = true;
    h.run_steps(3);
}

/// On phones and tablets a tap on the camera button, while it is on, opens a menu with
/// what the camera can do; the phone's call view and the tablet's sidebar alike.
#[test]
fn camera_button_opens_a_menu_while_on() {
    use crate::camera::{Controls, Pick};
    let data = tempfile::tempdir().unwrap();
    for dark in [true, false] {
        for size in [Vec2::new(390.0, 844.0), Vec2::new(820.0, 1180.0)] {
            let mut h = in_call(dark, size, data.path());
            let back = Controls {
                flip: true,
                torch: Some(false),
                busy: false,
            };
            camera_on(&mut h, back);
            // Our own picture is only on the stage, never in a sidebar preview.
            assert!(h.query_by_label(t!("camera.preview")).is_none());
            assert!(h.query_by_label(t!("call.camera_off")).is_none());
            let button = h.get_by_label(t!("camera.camera")).rect();
            if size.x < 400.0 {
                assert!(button.bottom() > size.y - 40.0, "the call view's bar");
            } else {
                let sidebar = RAIL_WIDTH + home(&h).layout.channels;
                assert!(button.right() <= sidebar, "the sidebar's card");
            }
            capture(&mut h, size, dark, "camera");

            h.get_by_label(t!("camera.camera")).click();
            h.run_steps(3);
            assert!(h.query_by_label(t!("camera.flip")).is_some());
            assert!(h.query_by_label(t!("camera.torch_on")).is_some());
            assert!(h.query_by_label(t!("call.camera_off")).is_some());
            for item in [t!("camera.flip"), t!("call.camera_off")] {
                let rect = h.get_by_label(item).rect();
                assert!(
                    rect.min.x >= 0.0 && rect.max.x <= size.x,
                    "{item}: {rect:?}"
                );
                assert!(
                    rect.min.y >= 0.0 && rect.max.y <= size.y,
                    "{item}: {rect:?}"
                );
            }
            capture(&mut h, size, dark, "camera-menu");
            h.get_by_label(t!("camera.torch_on")).click();
            h.run_steps(3);
            assert_eq!(home(&h).voice.camera.test_picks, [Pick::Torch(true)]);
            assert!(home(&h).voice.camera.on);
            assert!(h.query_by_label(t!("camera.flip")).is_none(), "closed");

            // Only what the camera can do: one front camera, without a light.
            h.state_mut().as_mut().unwrap().0.voice.camera.fake = Some(Controls::default());
            h.run_steps(2);
            h.get_by_label(t!("camera.camera")).click();
            h.run_steps(3);
            assert!(h.query_by_label(t!("camera.flip")).is_none());
            assert!(h.query_by_label(t!("camera.torch_on")).is_none());
            h.get_by_label(t!("call.camera_off")).click();
            h.run_steps(3);
            assert!(!home(&h).voice.camera.on);
            assert!(h.query_by_label(t!("call.camera_off")).is_none());

            // Off, a tap turns it straight back on.
            h.get_by_label(t!("call.camera_on")).click();
            h.run_steps(3);
            assert!(home(&h).voice.camera.on);
            assert!(h.query_by_label(t!("call.camera_off")).is_none(), "no menu");
        }
    }
}

/// The connection popup from the voice panel's signal bars: the channel's audio
/// quality by the connection state, and everything inside the window on a phone
/// (in the sidebar drawer) and on a desktop.
#[test]
fn connection_popup_shows_audio_quality_and_fits() {
    use crate::server::TrackStats;
    use rusttalk_core::client::voice::{CallTraffic, Traffic, VideoFormat};
    let data = tempfile::tempdir().unwrap();
    for (size, dark) in [Vec2::new(390.0, 844.0), Vec2::new(1100.0, 700.0)]
        .into_iter()
        .flat_map(|size| [(size, true), (size, false)])
    {
        let mut h = in_call(dark, size, data.path());
        let home = &mut h.state_mut().as_mut().unwrap().0;
        home.layout.list = true;
        home.servers[0].dir.categories[0].channels[0].audio_kbps = 96;
        let pair = |up: f64, down: f64, sent: u64, got: u64| {
            [
                Traffic {
                    bytes: sent,
                    bps: up * 1000.0,
                },
                Traffic {
                    bytes: got,
                    bps: down * 1000.0,
                },
            ]
        };
        let none = pair(0.0, 0.0, 0, 0);
        let track = |person, mine, kbps, video: Option<(u32, u32, f64)>| TrackStats {
            person,
            sid: format!("{mine}"),
            mine,
            screen: false,
            app: None,
            kbps,
            video: video.map(|(width, height, fps)| VideoFormat { width, height, fps }),
            detail: None,
            jitter_ms: None,
            lost: None,
            received: None,
        };
        let traffic = CallTraffic::from_sources([
            pair(95.0, 1.0, 1_090_000, 800_000),
            none,
            pair(0.0, 2_800.0, 0, 34_880_000),
            none,
            none,
        ]);
        for at in 0..120u32 {
            let spike = if at % 40 == 0 { 30.0 } else { 0.0 };
            let stats = Stats {
                ping_ms: Some(14.0 + f64::from(at % 7) + spike),
                lost_in: Some(i64::from(at / 30)),
                received_in: Some(u64::from(at) * 50),
                jitter_ms: Some(2.0),
                lost_out: Some(0),
                traffic,
                tracks: vec![
                    track(ME, true, 95.0, None),
                    track(ANN, false, 2_800.0, Some((1920, 1080, 30.0))),
                ],
            };
            home.voice.link.push(&stats);
            home.voice.call.as_mut().unwrap().stats = stats;
        }
        h.run_steps(3);
        h.get_by_label(t!("call.connection_info")).click();
        h.run_steps(4);
        let quality = format!("🎵  {} · 96 kbps", t!("home.audio_quality_label"));
        let settings = format!("⚙  {}", t!("call.voice_settings"));
        for label in [
            t!("call.connection"),
            &quality,
            t!("call.track_screen"),
            &settings,
        ] {
            let rect = h.get_by_label(label).rect();
            assert!(
                rect.min.x >= 0.0 && rect.max.x <= size.x && rect.max.y <= size.y,
                "{label} inside {size:?}: {rect:?}"
            );
        }
        // Kinds of traffic that never ran are left out of the table.
        assert!(h.query_by_label(t!("call.track_camera")).is_none());
        capture(&mut h, size, dark, "connection");
        h.get_by_label(t!("common.details")).click();
        h.run_steps(4);
        h.get_by_label(t!("call.jitter")).scroll_to_me();
        h.run_steps(4);
        let rect = h.get_by_label("1920×1080 · 30 fps · 2800 kbps").rect();
        assert!(rect.max.x <= size.x, "{rect:?}");
        capture(&mut h, size, dark, "connection-details");
    }
}

/// Android's call notification (#619): its buttons act without a frame (no window in
/// the background), and the next frame catches up without leaving twice.
#[test]
fn call_notification_buttons_work_without_a_frame() {
    use crate::call::notice::{self, Button, Shown};
    let (mut base, mut sent) = files_harness(true);
    let mut sent = move || std::iter::from_fn(|| sent.try_recv().ok()).collect::<Vec<_>>();
    let mut home = base.state_mut().take().unwrap();
    home.voice.call = Some(Call {
        server: home.servers[0].address.clone(),
        channel: PROJECTS,
        state: CallState::Connected,
        stats: Stats::default(),
        can_talk: true,
        can_share_video: true,
    });
    let shown = Shown {
        name: "projects".into(),
        server: "Friends".into(),
        muted: false,
        can_mute: true,
    };
    assert_eq!(notice::frame(&mut home), Some(shown.clone()));
    assert_eq!(notice::frame(&mut home), None, "unchanged: nothing to send");
    sent();

    assert!(notice::press(Button::Mute as i32));
    assert!(home.voice.audio.muted());
    assert!(matches!(sent()[..], [Command::SyncVoiceStatus]));
    let muted = notice::frame(&mut home).expect("the button changed");
    assert!(muted.muted);
    // Deafened counts as muted, and unmuting undeafens, like the app's mic button.
    home.voice.audio.set_muted(false);
    home.voice.audio.set_deafened(true);
    assert!(!notice::press(Button::Mute as i32));
    assert!(!home.voice.audio.deafened());
    assert!(matches!(sent()[..], [Command::SyncVoiceStatus]));
    assert_eq!(notice::frame(&mut home), Some(shown));
    assert!(!notice::press(7), "unknown buttons do nothing");
    assert!(sent().is_empty());

    // A moderator's mute: no Mute button, and a stale one does nothing.
    home.servers[0].dir.members.edit()[0].voice_muted = true;
    assert!(notice::frame(&mut home).is_some_and(|shown| !shown.can_mute));
    assert!(!notice::press(Button::Mute as i32));
    assert!(!home.voice.audio.muted());
    assert!(sent().is_empty());

    // Tapping it shows the call.
    home.view = View::Pokes;
    notice::open();
    assert_eq!(notice::frame(&mut home), None);
    assert!(matches!(home.view, View::Server(0)));
    assert_eq!(home.servers[0].open, Some(PROJECTS));
    sent();

    notice::press(Button::HangUp as i32);
    assert!(matches!(sent()[..], [Command::LeaveVoice]));
    assert!(home.voice.call.is_some(), "no frame ran yet");
    assert_eq!(notice::frame(&mut home), None);
    assert!(home.voice.call.is_none());
    assert!(sent().is_empty(), "left once");
    assert!(!notice::press(Button::HangUp as i32), "out of a call");
    assert!(sent().is_empty());
}

/// The call view's full-screen button covers the window with the whole call, also
/// with nobody sharing; the button again or Escape leaves, and the call goes on.
#[test]
fn the_whole_call_goes_full_screen() {
    let data = tempfile::tempdir().unwrap();
    for dark in [true, false] {
        for size in [Vec2::new(390.0, 844.0), Vec2::new(1100.0, 700.0)] {
            let mut h = in_call(dark, size, data.path());
            assert!(
                h.query_by_label(t!("call.voice_connected")).is_some() || home(&h).layout.phone
            );
            hover_call(&mut h, size);
            h.get_by_label(t!("call.full_screen")).click();
            h.run_steps(3);
            assert!(home(&h).voice.stage.whole);
            // Only the call: no sidebar, no chat, and the way back.
            assert!(h.query_by_label(t!("call.voice_connected")).is_none());
            assert!(h.query_by_label(t!("layout.hide_chat")).is_none());
            assert!(h.query_by_label(t!("call.exit_full_screen")).is_some());
            // The call's buttons float over the bottom, and hide when idle.
            let leave = h.get_by_label(t!("call.leave")).rect();
            assert!(leave.bottom() > size.y - 80.0, "{size:?}: {leave:?}");
            capture(&mut h, size, dark, "whole");
            for _ in 0..2 {
                h.input_mut().time = Some(1000.0);
                h.step();
            }
            assert!(h.query_by_label(t!("call.leave")).is_none(), "{size:?}");
            capture(&mut h, size, dark, "whole-idle");
            h.hover_at(egui::pos2(size.x / 2.0, size.y / 2.0));
            for _ in 0..2 {
                h.input_mut().time = Some(1000.5);
                h.step();
            }
            assert!(h.query_by_label(t!("call.leave")).is_some(), "{size:?}");

            h.key_press(egui::Key::Escape);
            h.run_steps(3);
            assert!(!home(&h).voice.stage.whole);
            assert!(home(&h).voice.call.is_some());

            hover_call(&mut h, size);
            h.get_by_label(t!("call.full_screen")).click();
            h.run_steps(3);
            h.get_by_label(t!("call.exit_full_screen")).click();
            h.run_steps(3);
            assert!(!home(&h).voice.stage.whole);
        }
    }
}

/// The member list says "(you)" after your own name unless that setting is off.
#[test]
fn you_after_your_name_can_be_left_out() {
    let data = tempfile::tempdir().unwrap();
    let size = Vec2::new(1100.0, 700.0);
    let mut h = in_call(true, size, data.path());
    let you = t!("home.name_you", name = "Me");
    assert!(h.query_all_by_label(&you).next().is_some());
    let audio = h.state().as_ref().unwrap().0.voice.audio.clone();
    let mut settings = audio.settings();
    settings.show_you = false;
    audio.set_settings(settings);
    h.run_steps(3);
    assert!(h.query_all_by_label(&you).next().is_none());
}

/// Full screen: a right click on the floating call bar is the buttons', not the
/// picture's behind it, and the mic there picks its device as in the sidebar.
#[test]
fn full_screen_right_clicks_reach_the_call_bar() {
    let data = tempfile::tempdir().unwrap();
    let size = Vec2::new(1100.0, 700.0);
    let mut h = in_call(true, size, data.path());
    h.state_mut().as_mut().unwrap().0.voice.stage.whole = true;
    h.run_steps(3);
    // The bar shows while the pointer moves.
    h.hover_at(egui::pos2(size.x / 2.0, size.y / 2.0));
    h.run_steps(2);
    // The bar's mic: the lowest "Mute" (tiles have one for each person too).
    let lowest = |h: &Harness<'_, Option<Screen>>| {
        h.get_all_by_label(t!("call.mute"))
            .max_by(|a, b| a.rect().bottom().total_cmp(&b.rect().bottom()))
            .unwrap()
            .rect()
            .center()
    };
    let mic = lowest(&h);
    h.hover_at(mic);
    h.run_steps(2);
    h.get_all_by_label(t!("call.mute"))
        .find(|node| node.rect().center() == mic)
        .unwrap()
        .click_secondary();
    h.run_steps(3);
    assert!(
        h.query_by_label(t!("call.voice_settings")).is_some(),
        "device menu"
    );
    assert!(
        h.query_by_label(t!("common.details")).is_none(),
        "not the picture's menu"
    );
    // Voice settings from there leaves full screen, so they show at once.
    h.get_by_label(t!("call.voice_settings")).click();
    h.run_steps(3);
    assert!(!h.state().as_ref().unwrap().0.voice.stage.whole);
    assert!(
        h.query_all_by_label(t!("call.input_mode")).next().is_some(),
        "voice settings"
    );
}

/// With the chat under the call on a wide window, the member list moves under the
/// call too, beside the chat, so the call spans the whole width.
#[test]
fn members_sit_under_the_call_beside_its_chat() {
    let data = tempfile::tempdir().unwrap();
    for dark in [true, false] {
        let size = Vec2::new(1100.0, 700.0);
        let mut h = in_call(dark, size, data.path());
        h.state_mut().as_mut().unwrap().0.layout.split.chat_hidden = false;
        h.run_steps(4);
        let members = h
            .get_by_label(&t!("home.members_count", count = 2).to_uppercase())
            .rect();
        assert!(members.top() > size.y / 3.0, "under the call: {members:?}");
        assert!(members.left() > size.x * 0.6, "beside the chat");
        capture(&mut h, size, dark, "members-under-call");
        // The call above, chat only: the list goes back beside everything.
        h.state_mut().as_mut().unwrap().0.layout.split.chat_hidden = true;
        h.run_steps(4);
        let members = h
            .get_by_label(&t!("home.members_count", count = 2).to_uppercase())
            .rect();
        assert!(members.top() < size.y / 3.0, "beside the call: {members:?}");
    }
}

/// The member list under the call keeps its handle: dragging its left edge widens it.
#[test]
fn the_member_list_under_the_call_resizes() {
    let data = tempfile::tempdir().unwrap();
    let size = Vec2::new(1100.0, 700.0);
    let mut h = in_call(true, size, data.path());
    h.state_mut().as_mut().unwrap().0.layout.split.chat_hidden = false;
    h.run_steps(4);
    let before = home(&h).layout.members;
    let edge = h
        .get_by_role_and_label(egui::Role::Splitter, t!("home.resize_members"))
        .rect()
        .center();
    assert!(
        edge.y > size.y / 3.0,
        "on the list under the call: {edge:?}"
    );
    let to = edge - Vec2::new(40.0, 0.0);
    h.hover_at(edge);
    h.step();
    h.drag_at(edge);
    h.step();
    for step in 1..=4 {
        h.hover_at(edge + (to - edge) * step as f32 / 4.0);
        h.step();
    }
    h.drop_at(to);
    h.run_steps(3);
    let after = home(&h).layout.members;
    assert!(after > before + 20.0, "{before} -> {after}");
}

/// The member list under the call: a click on someone shows their card, a right
/// click their menu, as beside the chat.
#[test]
fn the_member_list_under_the_call_takes_clicks() {
    let data = tempfile::tempdir().unwrap();
    let size = Vec2::new(1100.0, 700.0);
    let mut h = in_call(true, size, data.path());
    h.state_mut().as_mut().unwrap().0.layout.split.chat_hidden = false;
    h.run_steps(4);
    let row = |h: &Harness<'_, Option<Screen>>| {
        h.get_all_by_role_and_label(egui::Role::Button, "Ann")
            .find(|node| node.rect().left() > size.x * 0.6 && node.rect().top() > size.y * 0.5)
            .map(|node| node.rect())
            .expect("Ann in the member list under the call")
    };
    let at = row(&h).center();
    h.get_all_by_role_and_label(egui::Role::Button, "Ann")
        .find(|node| node.rect().center() == at)
        .unwrap()
        .click();
    h.run_steps(4);
    capture(&mut h, size, true, "member-card");
    assert!(
        h.query_by_label(t!("home.message")).is_some(),
        "the card opened"
    );
    h.key_press(egui::Key::Escape);
    h.run_steps(4);
    h.get_all_by_role_and_label(egui::Role::Button, "Ann")
        .find(|node| node.rect().center() == at)
        .unwrap()
        .click_secondary();
    h.run_steps(4);
    capture(&mut h, size, true, "member-menu");
    assert!(
        h.query_by_label(t!("common.details")).is_some(),
        "the menu opened"
    );
}

/// The voice panel shows who is in the call; a right click on someone there opens
/// their menu.
#[test]
fn the_voice_panel_shows_who_is_in_the_call() {
    let data = tempfile::tempdir().unwrap();
    for dark in [true, false] {
        let size = Vec2::new(1100.0, 700.0);
        let mut h = in_call(dark, size, data.path());
        let sidebar = RAIL_WIDTH + home(&h).layout.channels;
        let pictures = |h: &Harness<'_, Option<Screen>>, name: &str| {
            h.get_all_by_role_and_label(egui::Role::Button, name)
                .filter(|node| node.rect().right() <= sidebar && node.rect().width() < 30.0)
                .map(|node| node.rect())
                .collect::<Vec<_>>()
        };
        let ann = pictures(&h, "Ann");
        assert_eq!(ann.len(), 1, "Ann's picture in the voice panel: {ann:?}");
        capture(&mut h, size, dark, "voice-panel");
        h.get_all_by_role_and_label(egui::Role::Button, "Ann")
            .find(|node| node.rect() == ann[0])
            .unwrap()
            .click_secondary();
        h.run_steps(3);
        assert!(h.query_by_label(t!("common.details")).is_some());
    }
}

/// A big call shows at most 16 pictures and a count of the rest, so it can't push
/// the channel list out of the sidebar.
#[test]
fn a_big_call_caps_the_voice_panel_pictures() {
    let data = tempfile::tempdir().unwrap();
    let size = Vec2::new(1100.0, 700.0);
    let mut h = in_call(true, size, data.path());
    {
        let peers = h.state_mut().as_mut().unwrap().0.servers[0]
            .voice
            .get_mut(&PROJECTS)
            .unwrap();
        let template = peers[0].clone();
        for n in 2..20u8 {
            let mut extra = template.clone();
            extra.person = [n; 32];
            extra.unknown = true;
            peers.push(extra);
        }
        // You joined last: your picture still comes first, never behind the count.
        let me = peers.remove(0);
        peers.push(me);
    }
    h.run_steps(3);
    assert!(
        h.query_by_label("+4").is_some(),
        "20 people: 16 pictures and +4"
    );
    let sidebar = RAIL_WIDTH + home(&h).layout.channels;
    let in_panel = |rect: egui::Rect| rect.right() <= sidebar && rect.width() < 30.0;
    assert!(
        h.query_all_by_role_and_label(egui::Role::Button, "Me")
            .any(|node| in_panel(node.rect())),
        "your own picture is shown"
    );
    // Unidentified devices are labelled as such and can't be clicked.
    let unknown = t!("server.unknown_device");
    assert!(
        h.query_all_by_role_and_label(egui::Role::Image, unknown)
            .any(|node| in_panel(node.rect()))
    );
    assert!(
        !h.query_all_by_role_and_label(egui::Role::Button, unknown)
            .any(|node| in_panel(node.rect()))
    );
}

/// The share dialog: windows and screens in tabs of pictures, the stream's settings
/// behind the gear, and Share starts the picked one with them.
#[test]
fn share_dialog_picks_from_pictures() {
    use crate::call::{Sharing, share_picker};
    use crate::screen::{Kind, Target};
    // Made-up entries, so the test runs everywhere and never shows this computer's windows.
    let mut targets: Vec<_> = [
        ("Screen 1", Kind::Monitor),
        ("Screen 2", Kind::Monitor),
        ("Notes", Kind::Window),
        ("Browser", Kind::Window),
        ("Paint", Kind::Window),
    ]
    .into_iter()
    .map(|(name, kind)| Target::for_tests(name, kind))
    .collect();
    targets.push(Target::device(rusttalk_core::camera::CameraDevice::named(
        "Capture card",
    )));
    let data = tempfile::tempdir().unwrap();
    for dark in [true, false] {
        for size in [Vec2::new(390.0, 844.0), Vec2::new(1100.0, 700.0)] {
            let mut h = in_call(dark, size, data.path());
            share_picker::open_with(
                &mut h.state_mut().as_mut().unwrap().0.voice,
                targets.clone(),
            );
            h.run_steps(3);
            h.get_by_role_and_label(egui::Role::RadioButton, "Notes")
                .click();
            h.run_steps(2);
            capture(&mut h, size, dark, "share-picker");
            h.get_by_label(t!("call.stream_settings")).click();
            h.run_steps(3);
            capture(&mut h, size, dark, "share-picker-gear");
            h.get_by_label(t!("call.mode_gaming")).click();
            h.run_steps(3);
            h.get_by_label(&format!("🖥  {}", t!("call.screens")))
                .click();
            h.run_steps(2);
            assert!(
                h.query_by_role_and_label(egui::Role::RadioButton, "Screen 2")
                    .is_some()
            );
            assert!(
                h.query_by_role_and_label(egui::Role::RadioButton, "Browser")
                    .is_none()
            );
            // Notes is picked but not on this tab, so Share waits for a screen.
            assert!(
                h.get_by_label(t!("call.share"))
                    .accesskit_node()
                    .is_disabled()
            );
            h.get_by_label(&format!("📷  {}", t!("call.devices")))
                .click();
            h.run_steps(2);
            let card = h.query_by_role_and_label(egui::Role::RadioButton, "Capture card");
            assert!(card.is_some());
            capture(&mut h, size, dark, "share-picker-devices");
            h.get_by_label(&format!("🗗  {}", t!("call.windows")))
                .click();
            h.run_steps(2);
            h.get_by_label(t!("call.share")).click();
            h.run_steps(3);
            let voice = &home(&h).voice;
            assert!(voice.sharing == Sharing::Starting, "sharing started");
            let s = voice.audio.settings();
            assert_eq!((s.screen_height, s.screen_fps), (Some(1440), 60));
        }
    }
}

/// The biggest "Ann" button: the sidebar lists her too.
fn ann_tile(h: &Harness<'_, Option<Screen>>) -> egui::Rect {
    h.get_all_by_role_and_label(egui::Role::Button, "Ann")
        .map(|node| node.rect())
        .max_by(|a, b| a.area().total_cmp(&b.area()))
        .unwrap()
}

/// A left click at `pos` at `time` seconds.
fn click_at(h: &mut Harness<'_, Option<Screen>>, pos: egui::Pos2, time: f64) {
    h.input_mut().time = Some(time);
    h.event(egui::Event::PointerMoved(pos));
    for pressed in [true, false] {
        h.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
    }
    h.run_steps(3);
}

/// A click on someone's tile focuses them and a later one lets go; a double click
/// (two clicks within egui's 0.3 seconds) focuses once instead of flashing.
#[test]
fn a_click_focuses_a_tile_and_a_double_click_keeps_it() {
    let data = tempfile::tempdir().unwrap();
    let size = Vec2::new(1100.0, 700.0);
    let mut h = in_call(true, size, data.path());
    let before = ann_tile(&h).area();
    let spot = ann_tile(&h).center();
    click_at(&mut h, spot, 10.0);
    let focused = ann_tile(&h).area();
    assert!(focused > before * 1.5, "{before} -> {focused}");
    let spot = ann_tile(&h).center();
    click_at(&mut h, spot, 12.0);
    assert!(ann_tile(&h).area() < focused, "a later click lets go");

    let spot = ann_tile(&h).center();
    click_at(&mut h, spot, 20.0);
    click_at(&mut h, spot, 20.2);
    let area = ann_tile(&h).area();
    assert!(area > before * 1.5, "still focused: {before} -> {area}");
}

/// A right click on a tile keeps the person menu, and its Profile item opens the
/// card with their bio, in whole-call full screen too.
#[test]
fn a_tiles_menu_keeps_its_items_and_opens_the_card() {
    const BIO: &str = "Plays the cello on Sundays";
    let data = tempfile::tempdir().unwrap();
    let size = Vec2::new(1100.0, 700.0);
    for whole in [false, true] {
        let mut h = in_call(true, size, data.path());
        {
            let home = &mut h.state_mut().as_mut().unwrap().0;
            let mut members = home.servers[0].dir.members.edit();
            let ann = members.iter_mut().find(|m| m.person == ANN).unwrap();
            ann.bio = Some(BIO.into());
            drop(members);
            home.voice.stage.whole = whole;
        }
        h.run_steps(3);
        h.get_all_by_role_and_label(egui::Role::Button, "Ann")
            .max_by(|a, b| a.rect().area().total_cmp(&b.rect().area()))
            .unwrap()
            .click_secondary();
        h.run_steps(3);
        assert!(
            h.query_by_label(t!("common.details")).is_some(),
            "the person menu"
        );
        assert!(h.query_by_label(BIO).is_none(), "no card yet");
        h.get_by_label(t!("person.profile")).click();
        h.run_steps(3);
        assert!(h.query_by_label(BIO).is_some(), "the card, whole: {whole}");
        assert_eq!(h.state().as_ref().unwrap().0.voice.stage.whole, whole);
    }
}

/// On a touch screen, a long press on a tile opens the person menu and a tap on
/// Profile shows the card, though a lifted finger leaves no pointer position.
#[test]
fn a_long_press_on_a_tile_opens_the_card_on_touch() {
    use super::touch::finger;
    use egui::TouchPhase;
    const BIO: &str = "Plays the cello on Sundays";
    let data = tempfile::tempdir().unwrap();
    let mut h = in_call(true, Vec2::new(1100.0, 700.0), data.path());
    {
        let home = &mut h.state_mut().as_mut().unwrap().0;
        let mut members = home.servers[0].dir.members.edit();
        let ann = members.iter_mut().find(|m| m.person == ANN).unwrap();
        ann.bio = Some(BIO.into());
    }
    h.run_steps(3);
    let spot = ann_tile(&h).center();
    finger(&mut h, TouchPhase::Start, spot);
    h.run_steps(8);
    finger(&mut h, TouchPhase::End, spot);
    h.run_steps(2);
    let profile = h.get_by_label(t!("person.profile")).rect().center();
    finger(&mut h, TouchPhase::Start, profile);
    finger(&mut h, TouchPhase::End, profile);
    h.run_steps(3);
    assert!(h.query_by_label(BIO).is_some(), "the card shows");
}

/// A click on a tile that closes an open menu only closes it.
#[test]
fn a_click_that_closes_a_menu_does_not_focus() {
    let data = tempfile::tempdir().unwrap();
    let mut h = in_call(true, Vec2::new(1100.0, 700.0), data.path());
    let before = ann_tile(&h).area();
    h.get_all_by_role_and_label(egui::Role::Button, "Ann")
        .max_by(|a, b| a.rect().area().total_cmp(&b.rect().area()))
        .unwrap()
        .click_secondary();
    h.run_steps(3);
    assert!(h.query_by_label(t!("common.details")).is_some(), "the menu");
    let spot = ann_tile(&h).left_top() + Vec2::splat(12.0);
    click_at(&mut h, spot, 10.0);
    assert!(h.query_by_label(t!("common.details")).is_none(), "closed");
    let after = ann_tile(&h).area();
    assert!(after < before * 1.5, "not focused: {before} -> {after}");
}

/// Off the call the floating header is only faded out, so screen readers still
/// find it, and it shows while one of its buttons has keyboard focus.
#[test]
fn the_floating_header_stays_for_keyboards_and_screen_readers() {
    let data = tempfile::tempdir().unwrap();
    let size = Vec2::new(1100.0, 700.0);
    let mut h = in_call(true, size, data.path());
    h.state_mut().as_mut().unwrap().0.layout.split.chat_hidden = false;
    h.hover_at(egui::pos2(5.0, size.y - 5.0));
    h.run_steps(8);
    assert!(h.query_by_label(t!("call.full_screen")).is_some());
    assert!(h.query_by_label(t!("layout.hide_chat")).is_some());
    capture(&mut h, size, true, "header-faded");
    h.get_by_label(t!("call.full_screen")).focus();
    h.run_steps(8);
    assert!(h.ctx.memory(|m| m.focused()).is_some());
    capture(&mut h, size, true, "header-focused");
    h.key_press(egui::Key::Enter);
    h.run_steps(3);
    assert!(home(&h).voice.stage.whole);
}

/// A call too narrow for the floating header (a tablet with the chat beside a 20%
/// call) gets the full-width header, with every button inside the window.
#[test]
fn a_narrow_call_keeps_the_full_header() {
    let data = tempfile::tempdir().unwrap();
    for dark in [true, false] {
        let size = Vec2::new(820.0, 1180.0);
        let mut h = in_call(dark, size, data.path());
        let split = &mut h.state_mut().as_mut().unwrap().0.layout.split;
        split.chat_hidden = false;
        split.side_by_side = true;
        split.ratio = 0.2;
        h.run_steps(4);
        let full = h.get_by_label(t!("call.full_screen")).rect();
        assert!(full.right() <= size.x && full.left() >= 0.0, "{full:?}");
        assert!(full.top() < 80.0, "in the header: {full:?}");
        capture(&mut h, size, dark, "narrow-call");
    }
}

/// A short window with the chat below a call dragged small still shows the tiles:
/// the call keeps room for its header, its chat button and a row of tiles.
#[test]
fn a_short_call_over_the_chat_keeps_its_tiles() {
    let data = tempfile::tempdir().unwrap();
    let size = Vec2::new(760.0, 480.0);
    let mut h = in_call(true, size, data.path());
    let split = &mut h.state_mut().as_mut().unwrap().0.layout.split;
    split.chat_hidden = false;
    split.side_by_side = false;
    split.ratio = 0.2;
    h.run_steps(4);
    let tile = h
        .get_all_by_role_and_label(egui::Role::Button, "Ann")
        .map(|node| node.rect())
        .max_by(|a, b| a.area().total_cmp(&b.area()))
        .unwrap();
    assert!(tile.height() >= 40.0 && tile.width() >= 40.0, "{tile:?}");
    capture(&mut h, size, true, "short-call");
}

/// With the chat beside a narrow call and the member list open, the header is
/// narrow: the View menu, full screen, the tabs and Members all stay
/// inside the pane.
#[test]
fn a_narrow_header_keeps_every_button_inside() {
    let data = tempfile::tempdir().unwrap();
    let size = Vec2::new(820.0, 1180.0);
    let mut h = in_call(true, size, data.path());
    {
        let layout = &mut h.state_mut().as_mut().unwrap().0.layout;
        layout.split.chat_hidden = false;
        layout.split.side_by_side = true;
        layout.split.ratio = 0.2;
        if !layout.members_shown() {
            layout.toggle_members();
        }
    }
    h.run_steps(4);
    let layout = &home(&h).layout;
    assert!(layout.members_shown());
    let left = RAIL_WIDTH + layout.channels;
    let right = size.x - layout.members;
    for label in [
        t!("layout.hide_members"),
        &format!("{} ⏷", t!("layout.view")),
        t!("call.full_screen"),
        t!("layout.tab_chat"),
        t!("files.shared_title"),
        t!("gallery.title"),
    ] {
        // The header's own: the voice panel has a More button too.
        let button = (h.query_all_by_label(label).map(|node| node.rect()))
            .min_by(|a, b| a.top().total_cmp(&b.top()))
            .unwrap();
        assert!(
            button.left() >= left && button.right() <= right,
            "{label} at {button:?} is outside {left}..{right}"
        );
    }
    capture(&mut h, size, true, "narrow-header");
    h.get_by_label(&format!("{} ⏷", t!("layout.view"))).click();
    h.run_steps(3);
    h.get_by_label(t!("call.presentation_mode"));
    h.key_press(egui::Key::Escape);
    h.run_steps(3);
    h.get_by_label(t!("call.full_screen")).click();
    h.run_steps(3);
    assert!(home(&h).voice.stage.whole);
}

/// Enter on the chat button shows the chat, and a second Enter hides it again:
/// the new chat pane doesn't hand the button's focus to the member list's.
#[test]
fn two_enters_on_the_chat_button_toggle_the_chat() {
    let data = tempfile::tempdir().unwrap();
    let size = Vec2::new(1100.0, 700.0);
    let mut h = in_call(true, size, data.path());
    h.state_mut().as_mut().unwrap().0.layout.split.chat_hidden = true;
    h.run_steps(4);
    let members = home(&h).layout.members_shown();
    h.get_by_label(t!("layout.show_chat")).focus();
    h.run_steps(3);
    h.key_press(egui::Key::Enter);
    h.run_steps(3);
    assert!(
        !home(&h).layout.call_split().chat_hidden,
        "first Enter shows it"
    );
    assert!(
        h.get_by_label(t!("layout.hide_chat")).is_focused(),
        "keeps focus"
    );
    h.key_press(egui::Key::Enter);
    h.run_steps(3);
    assert!(
        home(&h).layout.call_split().chat_hidden,
        "second Enter hides it"
    );
    assert_eq!(home(&h).layout.members_shown(), members);
}

/// The Friends page lists friends with a search, and on a wide window shows the
/// voice channels friends are talking in, with a button to join.
#[test]
fn friends_page_shows_who_is_active_now() {
    use crate::friends::Act;
    use rusttalk_core::client::FriendSignal;
    let data = tempfile::tempdir().unwrap();
    for dark in [true, false] {
        let size = Vec2::new(1100.0, 700.0);
        let mut h = in_call(dark, size, data.path());
        {
            let home = &mut h.state_mut().as_mut().unwrap().0;
            home.friends.act(ANN, Act::Add, "Ann", 1);
            home.friends
                .receive(ANN, ([1; 32], 2, FriendSignal::Accept), "Ann", 3);
            home.view = View::Direct(None);
            // Someone else's room: the button joins it.
            home.voice.call = None;
        }
        h.run_steps(4);
        capture(&mut h, size, dark, "friends-active-now");
        assert!(h.query_by_label(t!("friends.active_now")).is_some());
        assert!(
            h.query_by_label(&format!("📞 {}", t!("call.join_voice")))
                .is_some()
        );
        assert!(
            h.query_by_role_and_label(egui::Role::Button, t!("switcher.button"))
                .is_some()
        );
        capture(&mut h, size, dark, "friends-active-now");
        let join = format!("📞 {}", t!("call.join_voice"));
        let joinable = |h: &mut Harness<'static, Option<Screen>>,
                        edit: &dyn Fn(&mut crate::server::Server)| {
            edit(&mut h.state_mut().as_mut().unwrap().0.servers[0]);
            h.run_steps(4);
            h.query_by_label(&join).is_some()
        };
        // Ann fills the one place (your own devices don't count): Join would only fail.
        let limit = |n| {
            move |s: &mut crate::server::Server| s.dir.categories[0].channels[0].member_limit = n
        };
        assert!(!joinable(&mut h, &limit(1)));
        // Channel managers may join a full room.
        assert!(joinable(&mut h, &|s| s.dir.perms.manage_channels = true));
        assert!(!joinable(&mut h, &|s| s.dir.perms.manage_channels = false));
        assert!(joinable(&mut h, &limit(2)));
        // Nor while you are in a timeout.
        let timeout = |until| {
            move |s: &mut crate::server::Server| {
                let me = s.dir.me;
                for m in s.dir.members.edit().iter_mut().filter(|m| m.person == me) {
                    m.timeout_until = until;
                }
            }
        };
        assert!(!joinable(&mut h, &timeout(Some(i64::MAX))));
        assert!(joinable(&mut h, &timeout(None)));
        // A roster of a text channel never becomes a voice card.
        let card = |h: &Harness<'static, Option<Screen>>| h.query_by_label("🔊 projects").is_some();
        assert!(card(&h));
        assert!(!joinable(&mut h, &|s| s.dir.categories[0].channels[0].voice = false));
        assert!(!card(&h));
        assert!(joinable(&mut h, &|s| s.dir.categories[0].channels[0].voice = true));
        assert!(card(&h));
        // A dropped connection forgets who was where, so nobody stale shows after it.
        let ctx = h.ctx.clone();
        let home = &mut h.state_mut().as_mut().unwrap().0;
        let address = home.servers[0].address.clone();
        home.apply(
            &ctx,
            crate::net::Update::Status(address, Status::Offline),
            0.0,
        );
        assert!(home.servers[0].voice.is_empty());
        h.run_steps(4);
        assert!(h.query_by_label(t!("friends.active_empty")).is_some());
        assert!(
            h.query_by_label(&format!("📞 {}", t!("call.join_voice")))
                .is_none()
        );
        // A search that finds nobody says so, not "no friends yet".
        let home = &mut h.state_mut().as_mut().unwrap().0;
        home.friends_tab = crate::home::friends::Tab::All;
        home.friends_search = "zzz".into();
        h.run_steps(4);
        assert!(h.query_by_label(t!("settings.nothing_found")).is_some());
        assert!(h.query_by_label(t!("friends.empty_all")).is_none());
    }
}

/// A dropped API connection (or a switch of network route) forgets the other
/// rooms, but keeps the room of this device's call: the call can stay connected,
/// and a terminal watched there must not stop as if its sharer left.
#[test]
fn a_dropped_connection_keeps_the_calls_room_and_watch() {
    let data = tempfile::tempdir().unwrap();
    let mut h = in_call(true, Vec2::new(1100.0, 700.0), data.path());
    let other: Id = [77; 32];
    {
        let home = &mut h.state_mut().as_mut().unwrap().0;
        let server = &mut home.servers[0];
        let ann = (server.voice.get_mut(&PROJECTS).unwrap().iter_mut())
            .find(|p| p.person == ANN)
            .unwrap();
        ann.terminal = Some("ann-shell".into());
        let stale = ann.clone();
        server.voice.insert(other, vec![stale]);
        home.voice.terminals.watching = Some(("ann-shell".into(), None));
    }
    h.run_steps(2);
    let ctx = h.ctx.clone();
    let updates: [fn(url::Url) -> crate::net::Update; 2] =
        [crate::net::Update::ConnectionEnded, |address| {
            crate::net::Update::Status(address, Status::Offline)
        }];
    for update in updates {
        let home = &mut h.state_mut().as_mut().unwrap().0;
        let address = home.servers[0].address.clone();
        home.servers[0].voice.insert(other, vec![]);
        home.apply(&ctx, update(address), 0.0);
        assert!(
            !home.servers[0].voice.contains_key(&other),
            "other rooms go"
        );
        assert!(
            home.servers[0].voice.contains_key(&PROJECTS),
            "the call's stays"
        );
        h.run_steps(2);
        let home = &h.state().as_ref().unwrap().0;
        assert_eq!(home.voice.terminals.watched(), Some("ann-shell"));
    }
}

/// Watching a screen that sends sound: a sound button beside the sharer's name, green
/// while listening, and the Sound panel beside Members lists the stream.
#[test]
fn a_watched_screen_has_a_sound_button_and_the_sound_panel_lists_it() {
    for (size, dark) in [Vec2::new(1100.0, 1000.0), Vec2::new(1100.0, 1000.0)]
        .into_iter()
        .zip([true, false])
    {
        let data = tempfile::tempdir().unwrap();
        let mut h = in_call(dark, size, data.path());
        let screen = crate::server::Screen {
            viewers: 1,
            local: false,
            sid: "TR_screen".into(),
            name: "Ann's screen".into(),
            control: None,
        };
        {
            let home = &mut h.state_mut().as_mut().unwrap().0;
            let sid = "TR_sound".to_owned().try_into().unwrap();
            let ann = &mut home.servers[0].voice.get_mut(&PROJECTS).unwrap()[1];
            ann.apps = vec![(sid, "System sound".into())];
            ann.screens = vec![screen.clone()];
            crate::call::watch_for_test(home, &screen);
            home.layout.split.chat_hidden = false;
            home.layout.split.side_by_side = false;
        }
        h.run_steps(4);
        h.get_by_label(t!("call.stream_sound_on"));
        capture(&mut h, size, dark, "stream-sound-off");
        home(&h).voice.audio.set_listening("TR_sound", true);
        h.run_steps(4);
        h.get_by_label(t!("call.stream_sound_off"));
        assert!(
            crate::call::new_sound(home(&h)),
            "a new sound marks the button"
        );
        h.get_by_label(t!("layout.show_audio")).click();
        h.run_steps(4);
        assert!(home(&h).layout.audio_panel);
        assert!(!crate::call::new_sound(home(&h)), "the panel showed it");
        // Its volume in the channel list, and in the panel.
        let volume = format!("{}: System sound", t!("call.volume"));
        assert_eq!(h.query_all_by_label(&volume).count(), 2);
        // Playing loud: its level shows in the slider's track.
        let ann = home(&h).servers[0].voice[&PROJECTS][1].person;
        let stream = (ann, Some("System sound".to_owned()));
        home(&h)
            .voice
            .audio
            .play_app_for_test("TR_sound", stream, -25.0);
        h.run_steps(2);
        capture(&mut h, size, dark, "sound-panel");
        // Not listening: dimmed in the panel, with a Listen button.
        home(&h).voice.audio.set_listening("TR_sound", false);
        h.run_steps(4);
        let listen = format!("{}: System sound", t!("call.listen"));
        assert_eq!(h.query_all_by_label(&listen).count(), 2);
        capture(&mut h, size, dark, "sound-panel-off");
        // Members switches the same panel back.
        h.get_by_label(t!("layout.show_members")).click();
        h.run_steps(4);
        assert!(!home(&h).layout.audio_panel);
        assert!(home(&h).layout.members_shown());
    }
}

/// The Sound panel fits a phone and a small desktop window, in both themes.
#[test]
fn the_sound_panel_fits_phone_and_desktop() {
    for (size, dark) in [Vec2::new(390.0, 844.0), Vec2::new(1100.0, 700.0)]
        .into_iter()
        .flat_map(|size| [(size, true), (size, false)])
    {
        let data = tempfile::tempdir().unwrap();
        let mut h = in_call(dark, size, data.path());
        {
            let home = &mut h.state_mut().as_mut().unwrap().0;
            let sid = "TR_sound".to_owned().try_into().unwrap();
            let ann = &mut home.servers[0].voice.get_mut(&PROJECTS).unwrap()[1];
            ann.apps = vec![(sid, "System sound".into())];
            home.voice.audio.set_listening("TR_sound", true);
        }
        h.run_steps(2);
        h.get_by_label(t!("layout.show_audio")).click();
        h.run_steps(4);
        h.get_by_label(t!("call.audio_you"));
        let ann = home(&h).servers[0].voice[&PROJECTS][1].person;
        let stream = (ann, Some("System sound".to_owned()));
        home(&h)
            .voice
            .audio
            .play_app_for_test("TR_sound", stream, -25.0);
        h.run_steps(2);
        capture(&mut h, size, dark, "sound-panel-fit");
    }
}

/// A phone call into the room heads the Sound panel with its two choices, and is not
/// listed again under the person whose app carries it.
#[test]
fn a_phone_caller_heads_the_sound_panel_with_listen_and_talk() {
    for dark in [true, false] {
        let size = Vec2::new(1100.0, 900.0);
        let data = tempfile::tempdir().unwrap();
        let mut h = in_call(dark, size, data.path());
        {
            let home = &mut h.state_mut().as_mut().unwrap().0;
            let sid = "TR_phone".to_owned().try_into().unwrap();
            let ann = &mut home.servers[0].voice.get_mut(&PROJECTS).unwrap()[1];
            ann.apps = vec![(sid, "Grandma".into())];
            let call = rusttalk_core::client::voice::phone::Call {
                host: "ann".into(),
                session: "s".into(),
                track: "TR_phone".into(),
            };
            let off = crate::phone::ConsentStatus::Off;
            home.voice.external_phones = vec![(call, "Grandma".into(), off)];
            home.layout.split.chat_hidden = false;
            home.layout.split.side_by_side = false;
        }
        h.run_steps(2);
        h.get_by_label(t!("layout.show_audio")).click();
        h.run_steps(4);
        h.get_by_label(t!("call.phone_listen"));
        h.get_by_label(t!("call.phone_talk"));
        let again = format!("{}: Grandma", t!("call.listen"));
        // Only its row in the channel list: the panel shows it once, on top.
        assert_eq!(h.query_all_by_label(&again).count(), 1);
        capture(&mut h, size, dark, "sound-panel-phone");
        // Chat beside the call: a narrower panel, and still nothing spills over.
        h.state_mut().as_mut().unwrap().0.layout.split.side_by_side = true;
        h.run_steps(4);
        h.get_by_label(t!("call.phone_talk"));
        capture(&mut h, size, dark, "sound-panel-beside");
    }
}
