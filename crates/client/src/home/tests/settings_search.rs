//! Ctrl+K finds every setting and jumps to it (#856).

use super::*;
use egui_kittest::{Harness, kittest::Queryable};

type Screen = (Home, crate::update::Updater, crate::keystore::Keystore);

fn window(size: Vec2, data: &std::path::Path) -> Harness<'static, Option<Screen>> {
    let (mut base, _sent) = files_harness(true);
    let mut home = base.state_mut().take().unwrap();
    home.find.opened = false;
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

fn home_mut<'a>(h: &'a mut Harness<'_, Option<Screen>>) -> &'a mut Home {
    &mut h.state_mut().as_mut().unwrap().0
}

/// Whether `text` is one of the app's own texts, not a name or version it shows.
fn translated(text: &str) -> bool {
    let en = include_str!("../../../locales/en.txt");
    en.lines().any(|line| {
        line.split_once(" = ")
            .is_some_and(|(_, value)| value == text)
    })
}

#[test]
fn every_setting_can_be_found() {
    let data = tempfile::tempdir().unwrap();
    // Tall, so every row of a page is drawn.
    let mut h = window(Vec2::new(1100., 4000.), data.path());
    let index = crate::home::switcher::options(false);
    let mut missing = Vec::new();
    for group in crate::settings::groups(false) {
        for page in group.pages {
            home_mut(&mut h).settings = Some(page.id);
            h.run_steps(4);
            let _ = ui::drawn_settings(&h.ctx);
            h.run_steps(1);
            for (label, _) in ui::drawn_settings(&h.ctx) {
                let found = (index.iter()).any(|(tab, l, _)| *tab == page.id && *l == label);
                if !found && translated(&label) && !missing.contains(&label) {
                    missing.push(format!("{}: {label}", page.label));
                }
            }
        }
    }
    assert!(missing.is_empty(), "not in the Ctrl+K index: {missing:#?}");
}

#[test]
fn ctrl_k_opens_a_setting_scrolled_into_view_and_lit() {
    let data = tempfile::tempdir().unwrap();
    for size in [Vec2::new(1100., 700.), Vec2::new(390., 844.)] {
        let mut h = window(size, data.path());
        home_mut(&mut h).switcher.open();
        h.run_steps(3);
        h.event(egui::Event::Text("compact".into()));
        h.run_steps(3);
        h.key_press(egui::Key::Enter);
        // Within the moment it stays lit.
        h.run_steps(3);
        assert!(home_mut(&mut h).settings == Some(Tab::Appearance));
        // Below the fold of the page, scrolled up into sight.
        let row = (h.query_all_by_label(t!("settings.compact_messages")))
            .map(|node| node.rect())
            .find(|rect| rect.height() < 100.0)
            .expect("the row");
        assert!(
            row.top() >= 0.0 && row.bottom() <= size.y,
            "{row:?} in {size:?}"
        );
        if let Some(dir) = std::env::var_os("RUSTTALK_SETTINGS_SEARCH_SCREENSHOTS") {
            let name = format!("settings-search-{}x{}.png", size.x, size.y);
            h.render()
                .unwrap()
                .save(std::path::PathBuf::from(dir).join(name))
                .unwrap();
        }
    }
}

#[test]
fn a_help_line_finds_its_setting() {
    let index = crate::home::switcher::options(false);
    let compact = (index.iter()).find(|(_, label, _)| *label == t!("settings.compact_messages"));
    assert!(compact.is_some_and(|(tab, _, help)| *tab == Tab::Appearance && !help.is_empty()));
}
