use super::*;
use crate::rail::{Entry, Item};
use egui_kittest::{Harness, kittest::Queryable};

fn servers(names: &[(&str, u8)]) -> Home {
    let (mut fixture, _sent) = files_harness(true);
    let mut home = fixture.state_mut().take().unwrap();
    home.view = View::Server(0);
    for (name, id) in names {
        let known = KnownServer {
            address: format!("https://{}.example.org/", name.to_lowercase())
                .parse()
                .unwrap(),
            server_id: [*id; 32],
            tls_fingerprint: None,
        };
        let mut server = new_server(known, name, home.servers[0].commands.clone());
        server.dir = home.servers[0].dir.clone();
        server.dir.name = Some((*name).into());
        home.servers.push(server);
    }
    home
}

fn three_servers() -> Home {
    servers(&[("Camp", 4), ("Lake", 5)])
}

fn rail(home: Home, dark: bool, size: Vec2) -> Harness<'static, Home> {
    let mut h = Harness::builder()
        .with_size(size)
        .with_context_setup(ui::install)
        .with_theme(if dark {
            egui::Theme::Dark
        } else {
            egui::Theme::Light
        })
        .build_ui_state(
            |ui, home| {
                let colors = ui::colors(ui);
                Panel::left("servers")
                    .resizable(false)
                    .exact_size(RAIL_WIDTH)
                    .frame(panel_frame(colors.rail))
                    .show(ui, |ui| server_rail(ui, home));
                CentralPanel::default()
                    .frame(panel_frame(colors.main))
                    .show(ui, |_| {});
                dialogs(ui.ctx(), home);
            },
            home,
        );
    h.run_steps(3);
    h
}

/// The rail's buttons with these names from top to bottom.
fn shown(h: &Harness<'_, Home>, names: &[&str]) -> Vec<String> {
    let mut found: Vec<(f32, String)> = (names.iter())
        .filter_map(|name| {
            let node = h.query_by_role_and_label(Role::Button, name)?;
            Some((node.rect().top(), name.to_string()))
        })
        .collect();
    found.sort_by(|a, b| a.0.total_cmp(&b.0));
    found.into_iter().map(|(_, name)| name).collect()
}

fn pointer(pos: egui::Pos2, pressed: Option<bool>) -> egui::Event {
    match pressed {
        None => egui::Event::PointerMoved(pos),
        Some(pressed) => egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        },
    }
}

/// Press on `from`, move to `to` in steps, and let go there (after `before_drop`).
fn drag(
    h: &mut Harness<'_, Home>,
    from: egui::Pos2,
    to: egui::Pos2,
    before_drop: impl FnOnce(&mut Harness<'_, Home>),
) {
    h.event(pointer(from, None));
    h.event(pointer(from, Some(true)));
    h.run_steps(2);
    for step in 1..=6 {
        h.event(pointer(from + (to - from) * step as f32 / 6.0, None));
        h.run_steps(1);
    }
    before_drop(h);
    h.event(pointer(to, Some(false)));
    h.run_steps(3);
}

fn button(h: &Harness<'_, Home>, name: &str) -> Rect {
    h.get_by_role_and_label(Role::Button, name).rect()
}

#[test]
fn dragging_a_server_in_the_rail_saves_its_place() {
    for dark in [true, false] {
        let home = three_servers();
        let first = home.servers[0].name().to_owned();
        let mut h = rail(home, dark, Vec2::new(1100., 700.));
        let names = [first.as_str(), "Camp", "Lake"];
        assert_eq!(shown(&h, &names), names);

        // Lake goes above the first server.
        let from = button(&h, "Lake").center();
        let to = egui::pos2(from.x, button(&h, &first).top() + 4.0);
        drag(&mut h, from, to, |h| save(h, "dragging", dark));
        assert_eq!(shown(&h, &names), ["Lake", first.as_str(), "Camp"]);
        let home = h.state();
        let saved = home.voice.audio.snapshot().server_order.clone();
        let lake = home.servers[2].address.to_string();
        assert_eq!(saved.first(), Some(&lake));
        // Nothing else moved: the open server is still the one it was.
        assert!(home.view == View::Server(0));
        save(&mut h, "dropped", dark);
    }
}

#[test]
fn a_server_dropped_on_another_makes_a_folder_that_opens() {
    for dark in [true, false] {
        let home = servers(&[("Camp", 4), ("Lake", 5), ("Moor", 6)]);
        let first = home.servers[0].name().to_owned();
        let mut h = rail(home, dark, Vec2::new(1100., 700.));

        // Lake onto Camp: a closed folder of the two, where Camp was.
        let from = button(&h, "Lake").center();
        let to = button(&h, "Camp").center();
        drag(&mut h, from, to, |h| save(h, "merging", dark));
        let folder = "Camp, Lake";
        let names = [first.as_str(), folder, "Moor"];
        assert_eq!(shown(&h, &names), names);
        assert!(h.query_by_role_and_label(Role::Button, "Camp").is_none());
        let folders = h.state().voice.audio.snapshot().server_folders.clone();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].servers.len(), 2);
        save(&mut h, "folder-closed", dark);

        // A click opens it, its servers under it.
        h.get_by_role_and_label(Role::Button, folder).click();
        h.run_steps(3);
        let names = [first.as_str(), folder, "Camp", "Lake", "Moor"];
        assert_eq!(shown(&h, &names), names);
        save(&mut h, "folder-open", dark);

        // Moor dragged between Camp and Lake joins the folder.
        let from = button(&h, "Moor").center();
        let gap = (button(&h, "Camp").bottom() + button(&h, "Lake").top()) / 2.0;
        drag(&mut h, from, egui::pos2(from.x, gap), |_| {});
        let folder = "Camp, Moor, Lake";
        let names = [first.as_str(), folder, "Camp", "Moor", "Lake"];
        assert_eq!(shown(&h, &names), names);

        // Camp dragged below the folder leaves it.
        let from = button(&h, "Camp").center();
        let below = button(&h, "Lake").bottom() + 30.0;
        drag(&mut h, from, egui::pos2(from.x, below), |_| {});
        let folder = "Moor, Lake";
        let names = [first.as_str(), folder, "Moor", "Lake", "Camp"];
        assert_eq!(shown(&h, &names), names);
    }
}

#[test]
fn a_folder_gets_a_name_and_colour_from_its_settings() {
    let home = three_servers();
    let mut h = rail(home, true, Vec2::new(1100., 700.));
    let home = h.state_mut();
    let entries = crate::rail::new_folder(&home.rail(), 1, "f".into());
    home.save_rail(&entries);
    home.dialog = Some(Dialog::Folder("f".into(), String::new(), String::new()));
    h.run_steps(2);
    h.get_by_role(Role::TextInput).type_text("Games");
    h.run_steps(1);
    let blue = ui::ACCENTS.iter().find(|a| a.id == "blue").unwrap();
    h.get_by_role_and_label(Role::RadioButton, blue.label())
        .click();
    h.run_steps(1);
    save(&mut h, "folder-settings", true);
    h.get_by_role_and_label(Role::Button, t!("common.save"))
        .click();
    h.run_steps(3);
    let folder = h.state().voice.audio.snapshot().server_folders[0].clone();
    assert_eq!(
        (folder.name.as_str(), folder.color.as_str()),
        ("Games", "blue")
    );
    assert!(h.query_by_role_and_label(Role::Button, "Games").is_some());
}

#[test]
fn servers_and_folders_move_from_their_menus() {
    let mut home = servers(&[("Camp", 4), ("Lake", 5), ("Moor", 6)]);
    let order = |home: &Home| -> String {
        (home.rail().iter())
            .map(|entry| match entry {
                Entry::Server(i) => i.to_string(),
                Entry::Folder(_, members) => {
                    let inside: Vec<String> = members.iter().map(|m| m.to_string()).collect();
                    format!("[{}]", inside.join(""))
                }
            })
            .collect()
    };
    assert_eq!(order(&home), "0123");
    assert_eq!(home.can_step(&Item::Server(0)), (false, true));
    home.rail_step(&Item::Server(2), true);
    assert_eq!(order(&home), "0213");
    home.save_rail(&crate::rail::new_folder(&home.rail(), 1, "f".into()));
    assert_eq!(order(&home), "02[1]3");
    home.save_rail(&crate::rail::apply(
        &home.rail(),
        &Item::Server(3),
        &crate::rail::Place::InFolder("f".into(), None),
    ));
    assert_eq!(order(&home), "02[13]");
    home.rail_step(&Item::Folder("f".into()), true);
    assert_eq!(order(&home), "0[13]2");
    home.rail_step(&Item::Server(3), true);
    assert_eq!(order(&home), "0[31]2");
    assert_eq!(home.can_step(&Item::Server(1)), (true, false));
}

fn save(h: &mut Harness<'_, Home>, name: &str, dark: bool) {
    if let Some(dir) = std::env::var_os("RUSTTALK_RAIL_ORDER_SCREENSHOTS") {
        let theme = if dark { "dark" } else { "light" };
        let path = PathBuf::from(dir).join(format!("rail-{name}-{theme}.png"));
        h.render().unwrap().save(path).unwrap();
    }
}

#[test]
fn a_server_let_go_over_the_chat_stays_put() {
    let home = three_servers();
    let first = home.servers[0].name().to_owned();
    let mut h = rail(home, true, Vec2::new(1100., 700.));
    // Up to the first server's height, but out over the chat.
    let from = button(&h, "Lake").center();
    let to = egui::pos2(from.x + 500.0, button(&h, &first).top() + 4.0);
    drag(&mut h, from, to, |_| {});
    let names = [first.as_str(), "Camp", "Lake"];
    assert_eq!(shown(&h, &names), names);
    assert!(h.state().voice.audio.snapshot().server_order.is_empty());
}

/// "Servers along the top" (#851): the bar instead of the rail.
fn bar(home: Home, dark: bool, size: Vec2) -> Harness<'static, Home> {
    let mut settings = home.voice.audio.settings();
    settings.server_list = "top".into();
    home.voice.audio.set_settings(settings);
    let mut h = Harness::builder()
        .with_size(size)
        .with_context_setup(ui::install)
        .with_theme(if dark {
            egui::Theme::Dark
        } else {
            egui::Theme::Light
        })
        .build_ui_state(
            |ui, home| {
                let colors = ui::colors(ui);
                Panel::top("server bar")
                    .resizable(false)
                    .frame(server_bar_frame(colors.rail))
                    .show(ui, |ui| server_bar(ui, home));
                CentralPanel::default()
                    .frame(panel_frame(colors.main))
                    .show(ui, |_| {});
                dialogs(ui.ctx(), home);
            },
            home,
        );
    h.run_steps(3);
    h
}

/// The bar's buttons with these names from left to right.
fn across(h: &Harness<'_, Home>, names: &[&str]) -> Vec<String> {
    let mut found: Vec<(f32, String)> = (names.iter())
        .filter_map(|name| {
            let node = h.query_by_role_and_label(Role::Button, name)?;
            Some((node.rect().left(), name.to_string()))
        })
        .collect();
    found.sort_by(|a, b| a.0.total_cmp(&b.0));
    found.into_iter().map(|(_, name)| name).collect()
}

#[test]
fn the_bar_drags_servers_sideways_and_opens_folders_beside_them() {
    for dark in [true, false] {
        let home = servers(&[("Camp", 4), ("Lake", 5), ("Moor", 6)]);
        let first = home.servers[0].name().to_owned();
        let mut h = bar(home, dark, Vec2::new(1100., 700.));
        let dms = t!("home.direct_messages");
        let add = t!("home.add_server");
        let names = [dms, first.as_str(), "Camp", "Lake", "Moor", add];
        assert_eq!(across(&h, &names), names);
        let row = button(&h, "Camp").center().y;
        assert!((button(&h, "Moor").center().y - row).abs() < 1.0);

        // Lake goes before the first server.
        let from = button(&h, "Lake").center();
        let to = egui::pos2(button(&h, &first).left() + 4.0, from.y);
        drag(&mut h, from, to, |h| save(h, "bar-dragging", dark));
        let names = ["Lake", first.as_str(), "Camp", "Moor"];
        assert_eq!(across(&h, &names), names);

        // Moor onto Camp: a folder, which opens with its servers to its right.
        let from = button(&h, "Moor").center();
        let to = button(&h, "Camp").center();
        drag(&mut h, from, to, |_| {});
        let folder = "Camp, Moor";
        h.get_by_role_and_label(Role::Button, folder).click();
        h.run_steps(3);
        let names = ["Lake", first.as_str(), folder, "Camp", "Moor"];
        assert_eq!(across(&h, &names), names);
        assert!((button(&h, "Moor").center().y - row).abs() < 1.0);
        save(&mut h, "bar-folder-open", dark);
    }
}

#[test]
fn a_full_bar_scrolls_and_keeps_add_a_server_in_sight() {
    let names: Vec<(String, u8)> = (0..40).map(|i| (format!("Srv{i}"), 10 + i)).collect();
    let named: Vec<(&str, u8)> = names.iter().map(|(n, i)| (n.as_str(), *i)).collect();
    let width = 700.0;
    let mut h = bar(servers(&named), true, Vec2::new(width, 400.));
    let add = button(&h, t!("home.add_server"));
    assert!(add.right() <= width, "{add:?}");
    let before = button(&h, "Srv0").left();
    // The mouse wheel scrolls it sideways.
    h.event(egui::Event::PointerMoved(button(&h, "Srv3").center()));
    h.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: Vec2::new(0.0, -200.0),
        modifiers: Default::default(),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
    });
    h.run_steps(10);
    assert!(button(&h, "Srv0").left() < before - 50.0);
    assert_eq!(button(&h, t!("home.add_server")), add);
    save(&mut h, "bar-scrolled", true);
}
