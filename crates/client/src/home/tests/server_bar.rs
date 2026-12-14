//! "Servers along the top" (#851): the whole window with the bar, on a desktop across
//! the top, on a phone above the channel list in the drawer.

use super::*;
use egui_kittest::{Harness, kittest::Queryable};

type Screen = (Home, crate::update::Updater, crate::keystore::Keystore);

fn window(dark: bool, size: Vec2, data: &std::path::Path) -> Harness<'static, Option<Screen>> {
    let (mut base, _sent) = files_harness(dark);
    let mut home = base.state_mut().take().unwrap();
    home.view = View::Server(0);
    home.find.opened = false;
    home.layout.list = true;
    let mut settings = home.voice.audio.settings();
    settings.servers_on_top = true;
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
fn servers_sit_in_a_bar_above_the_channels() {
    let data = tempfile::tempdir().unwrap();
    for dark in [true, false] {
        for (size, phone) in [
            (Vec2::new(1100., 700.), false),
            (Vec2::new(390., 844.), true),
        ] {
            let h = window(dark, size, data.path());
            let dms = h.get_by_role_and_label(Role::Button, t!("home.direct_messages"));
            let add = h.get_by_role_and_label(Role::Button, t!("home.add_server"));
            // The channel's row in the list: the leftmost of its name.
            let channel = (h.query_all_by_label_contains("projects"))
                .map(|node| node.rect())
                .min_by(|a, b| a.left().total_cmp(&b.left()))
                .unwrap();
            // One row, above the channel list, starting at the left edge.
            assert!((dms.rect().center().y - add.rect().center().y).abs() < 1.0);
            assert!(dms.rect().bottom() < channel.top());
            assert!(dms.rect().left() < 30.0, "{:?}", dms.rect());
            assert!(add.rect().right() <= size.x);
            // A desktop gives the channels the rail's place.
            if !phone {
                assert!(channel.left() < 30.0, "{channel:?}");
            }
            if let Some(dir) = std::env::var_os("RUSTTALK_SERVER_BAR_SCREENSHOTS") {
                let theme = if dark { "dark" } else { "light" };
                let name = format!("server-bar-{}x{}-{theme}.png", size.x, size.y);
                let mut h = h;
                h.render()
                    .unwrap()
                    .save(PathBuf::from(dir).join(name))
                    .unwrap();
            }
        }
    }
}
