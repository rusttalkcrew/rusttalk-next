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
