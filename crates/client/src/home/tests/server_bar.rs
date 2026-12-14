//! Settings → Appearance → Server list (#851): the servers left, along the top or at
//! the right, slim or not, in the whole window. On a phone they stay in the drawer,
//! beside or above the channel list.

use super::*;
use egui_kittest::{Harness, kittest::Queryable};

type Screen = (Home, crate::update::Updater, crate::keystore::Keystore);

fn window(
    dark: bool,
    size: Vec2,
    data: &std::path::Path,
    place: &str,
    slim: bool,
) -> Harness<'static, Option<Screen>> {
    let (mut base, _sent) = files_harness(dark);
    let mut home = base.state_mut().take().unwrap();
    home.view = View::Server(0);
    home.find.opened = false;
    home.layout.list = true;
    let mut settings = home.voice.audio.settings();
    settings.server_list = place.into();
    settings.slim_servers = slim;
    settings.server_tree = place == "tree";
    if place == "tree" {
        // A second server, and it and Direct messages open beside the first.
        let known = KnownServer {
            address: "https://camp.example.org/".parse().unwrap(),
            server_id: [4; 32],
            tls_fingerprint: None,
        };
        let mut camp = new_server(known, "Camp", home.servers[0].commands.clone());
        camp.dir = home.servers[0].dir.clone();
        camp.dir.name = Some("Camp".into());
        home.servers.push(camp);
        settings.tree_open = (home.servers.iter())
            .map(|server| server.address.to_string())
            .chain(["dm".to_owned()])
            .collect();
    }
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
    h.run_steps(6);
    h
}

#[test]
fn the_server_list_goes_where_it_is_set() {
    let data = tempfile::tempdir().unwrap();
    for dark in [true, false] {
        for (size, phone) in [
            (Vec2::new(1100., 700.), false),
            (Vec2::new(390., 844.), true),
        ] {
            for (place, slim) in [
                ("top", false),
                ("top", true),
                ("right", false),
                ("right", true),
                ("left", true),
            ] {
                let h = window(dark, size, data.path(), place, slim);
                let dms = h.get_by_role_and_label(Role::Button, t!("home.direct_messages"));
                let add = h.get_by_role_and_label(Role::Button, t!("home.add_server"));
                let (dms, add) = (dms.rect(), add.rect());
                // The channel's row in the list: the leftmost of its name.
                let channel = (h.query_all_by_label_contains("projects"))
                    .map(|node| node.rect())
                    .min_by(|a, b| a.left().total_cmp(&b.left()))
                    .unwrap();
                let case = format!("{place} slim {slim} {size:?}");
                let button = if slim { SLIM_BUTTON } else { RAIL_BUTTON };
                assert!((dms.width() - button).abs() < 0.5, "{case}: {dms:?}");
                match place {
                    // One row above the channel list, from the left edge.
                    "top" => {
                        assert!((dms.center().y - add.center().y).abs() < 1.0, "{case}");
                        assert!(dms.bottom() < channel.top(), "{case}");
                        assert!(dms.left() < 30.0, "{case}: {dms:?}");
                        assert!(add.right() <= size.x, "{case}");
                    }
                    // A column right of the channel list; on a desktop at the
                    // window's edge, past the chat.
                    "right" => {
                        assert!((dms.center().x - add.center().x).abs() < 1.0, "{case}");
                        assert!(dms.left() > channel.right(), "{case}");
                        if !phone {
                            assert!(dms.right() > size.x - 60.0, "{case}: {dms:?}");
                        }
                    }
                    _ => assert!(dms.right() < channel.left(), "{case}"),
                }
                // Off the left edge, the channels take the rail's place.
                if !phone && place != "left" {
                    assert!(channel.left() < 30.0, "{case}: {channel:?}");
                }
                if let Some(dir) = std::env::var_os("RUSTTALK_SERVER_BAR_SCREENSHOTS") {
                    let theme = if dark { "dark" } else { "light" };
                    let slim = if slim { "-slim" } else { "" };
                    let name = format!(
                        "server-list-{place}{slim}-{}x{}-{theme}.png",
                        size.x, size.y
                    );
                    let mut h = h;
                    h.render()
                        .unwrap()
                        .save(PathBuf::from(dir).join(name))
                        .unwrap();
                }
            }
        }
    }
}

#[test]
fn the_server_tree_opens_servers_side_by_side_and_jumps_to_any_channel() {
    let data = tempfile::tempdir().unwrap();
    for dark in [true, false] {
        for size in [Vec2::new(1100., 700.), Vec2::new(390., 844.)] {
            let mut h = window(dark, size, data.path(), "tree", false);
            // No rail: Direct messages is a row in the tree, not a rail button.
            let dms = h.get_by_role_and_label(Role::Button, t!("home.direct_messages"));
            assert!(dms.rect().width() > 100.0, "{:?}", dms.rect());
            // Its Friends row right under it (the fixture's server is called Friends too).
            let below = dms.rect().bottom();
            let friends = (h.query_all_by_label(t!("friends.title")))
                .any(|node| (node.rect().top() - below).abs() < 12.0);
            assert!(friends, "no Friends row under Direct messages");
            // Both servers open, each with its channel under it.
            let camp = h.get_by_role_and_label(Role::Button, "Camp").rect();
            let channels: Vec<Rect> = (h.query_all_by_label_contains("projects"))
                .map(|node| node.rect())
                .filter(|rect| rect.left() < size.x / 2.0)
                .collect();
            assert_eq!(channels.len(), 2, "{channels:?}");
            assert!(channels.iter().any(|rect| rect.top() > camp.bottom()));
            assert!(
                channels
                    .iter()
                    .all(|rect| rect.left() > dms.rect().left() + 8.0)
            );
            if let Some(dir) = std::env::var_os("RUSTTALK_SERVER_BAR_SCREENSHOTS") {
                let theme = if dark { "dark" } else { "light" };
                let name = format!("server-tree-{}x{}-{theme}.png", size.x, size.y);
                h.render()
                    .unwrap()
                    .save(PathBuf::from(dir).join(name))
                    .unwrap();
            }
            // A channel of the other server opens it straight away.
            let under_camp = channels
                .iter()
                .find(|rect| rect.top() > camp.bottom())
                .unwrap();
            let at = under_camp.center();
            h.event(egui::Event::PointerMoved(at));
            for pressed in [true, false] {
                h.event(egui::Event::PointerButton {
                    pos: at,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                });
                h.run_steps(1);
            }
            h.run_steps(4);
            let home = &h.state().as_ref().unwrap().0;
            assert!(home.view == View::Server(1));
            assert_eq!(home.servers[1].open, Some(PROJECTS));
            // The header says which server; the start of the chat names the channel alone.
            assert!(h.query_by_label_contains("Camp / # projects").is_some());
            let home = &mut h.state_mut().as_mut().unwrap().0;
            let chat = home.servers[1].chats.entry(PROJECTS).or_default();
            (chat.at_start, chat.loading) = (true, false);
            h.run_steps(3);
            let start = t!("home.chat_start", channel = "# projects");
            assert!(h.query_by_label(&start).is_some(), "no {start:?}");
        }
    }
}
