//! A new device whose keys haven't arrived yet says it is waiting for them, instead of
//! showing the default names as if the server were empty (#834).
use super::*;
use egui_kittest::{Harness, kittest::Queryable};

/// `waiting`: a channel's name waits for its key; `named`: the server's name does too.
fn list(width: f32, height: f32, dark: bool, waiting: bool, named: bool) -> Harness<'static, Home> {
    let (mut fixture, _sent) = files_harness(dark);
    let mut home = fixture.state_mut().take().unwrap();
    home.view = View::Server(0);
    let server = &mut home.servers[0];
    // An owner, so the "Name your server" button would show for a server without a name.
    server.dir.perms.owner = true;
    server.dir.name = None;
    if waiting {
        server.dir.keys_pending = true;
        server.dir.server_name_pending = named;
        server.dir.categories[0].id = Some([4; 32]);
        server.dir.categories[0].name = t!("server.keys_pending").into();
        server.dir.categories[0].channels[0].name = t!("server.locked_channel").into();
    }
    let theme = if dark {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    };
    let mut h = Harness::builder()
        .with_size(Vec2::new(width, height))
        .with_context_setup(ui::install)
        .with_theme(theme)
        .build_ui_state(
            |ui, home| {
                let colors = ui::colors(ui);
                Panel::left("servers")
                    .resizable(false)
                    .exact_size(RAIL_WIDTH)
                    .frame(panel_frame(colors.rail))
                    .show(ui, |ui| server_rail(ui, home));
                let channels = if ui::is_phone(ui.ctx()) {
                    ui.available_width()
                } else {
                    layout::CHANNELS_WIDTH
                };
                Panel::left("channels")
                    .resizable(false)
                    .exact_size(channels)
                    .frame(panel_frame(colors.side))
                    .show(ui, |ui| sidebar(ui, home));
                CentralPanel::default()
                    .frame(panel_frame(colors.main))
                    .show(ui, |_| {});
            },
            home,
        );
    h.run_steps(3);
    h
}

#[test]
fn a_server_waiting_for_keys_says_so() {
    for ((width, height), dark) in [(390.0, 844.0), (1100.0, 700.0)]
        .into_iter()
        .flat_map(|size| [(size, true), (size, false)])
    {
        let mut h = list(width, height, dark, true, true);
        let help = t!("server.keys_pending_help");
        assert!(h.query_by_label(help).is_some(), "the wait is explained");
        assert!(
            h.query_by_label_contains("Friends").is_none(),
            "no placeholder name from the invite or a default"
        );
        assert!(
            h.query_by_label_contains(t!("server.locked_channel"))
                .is_some()
        );
        assert!(
            h.query_by_label(t!("home.name_your_server")).is_none(),
            "an owner isn't asked to name a server whose name is only still sealed"
        );
        if let Some(dir) = std::env::var_os("RUSTTALK_KEYS_PENDING_SCREENSHOTS") {
            let theme = if dark { "dark" } else { "light" };
            let name = format!("{theme}-{width}x{height}-keys-pending.png");
            h.render()
                .unwrap()
                .save(PathBuf::from(dir).join(name))
                .unwrap();
        }
        // Once the keys are here, none of it shows.
        let h = list(width, height, dark, false, false);
        assert!(h.query_by_label(help).is_none());
        assert!(h.query_by_label(t!("home.name_your_server")).is_some());
        // Only an old channel waits: an unnamed server is still just unnamed.
        let h = list(width, height, dark, true, false);
        assert!(h.query_by_label(help).is_some());
        assert!(h.query_all_by_label_contains("Friends").next().is_some());
        assert!(h.query_by_label(t!("home.name_your_server")).is_some());
    }
}
