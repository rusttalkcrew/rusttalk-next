//! The custom status (#774): a short line under your name that can clear itself.
//! Set from the status picker in the user bar; shown on profile cards, in the member
//! list and in the user bar.

use chrono::{Local, TimeZone};
use eframe::egui::{self, Label, Ui};

use super::Home;
use crate::{
    app::submitted,
    emoji,
    profile::{CustomStatus, STATUS_CHARS, status_problem},
    ui,
};

/// "Clear after" choices in seconds; `TODAY` ends at local midnight, `NEVER` stays.
const TODAY: i64 = -1;
const NEVER: i64 = 0;
const CLEAR_AFTER: [i64; 5] = [1800, 3600, 14_400, TODAY, NEVER];

/// The open "Custom status" dialog.
pub struct Dialog {
    text: String,
    clear_after: i64,
}

pub fn open(home: &mut Home) {
    let current = home.voice.audio.settings().custom_status;
    let text = current
        .live(crate::notify::unix_now())
        .map(|status| status.text.clone());
    home.custom_status = Some(Dialog {
        text: text.unwrap_or_default(),
        clear_after: TODAY,
    });
}

fn label(choice: i64) -> &'static str {
    match choice {
        1800 => t!("custom_status.after_30m"),
        3600 => t!("custom_status.after_1h"),
        14_400 => t!("custom_status.after_4h"),
        TODAY => t!("custom_status.after_today"),
        _ => t!("custom_status.after_never"),
    }
}

/// When a status set at `now` (unix seconds) with `choice` clears.
fn until(choice: i64, now: i64) -> Option<i64> {
    match choice {
        NEVER => None,
        TODAY => {
            let today = Local.timestamp_opt(now, 0).single()?.date_naive();
            let midnight = today.succ_opt()?.and_hms_opt(0, 0, 0)?;
            // Where summer time starts at midnight, that day has no 00:00: take the first time it has.
            (0..=8).find_map(|quarter| {
                let time = midnight + chrono::Duration::minutes(15 * quarter);
                Some(Local.from_local_datetime(&time).earliest()?.timestamp())
            })
        }
        seconds => Some(now.saturating_add(seconds)),
    }
}

pub fn dialog(ctx: &egui::Context, home: &mut Home) {
    let Some(mut open) = home.custom_status.take() else {
        return;
    };
    let (mut save, mut cancel) = (false, false);
    let problem = status_problem(&open.text);
    let title = t!("custom_status.title");
    let ((), dismissed) = ui::dialog(ctx, "custom-status", title, |ui| {
        let heading = ui.label(ui::bold(t!("custom_status.label")));
        let field = ui
            .add(
                ui::field(&mut open.text)
                    .char_limit(STATUS_CHARS)
                    .hint_text(t!("custom_status.hint"))
                    .desired_width(f32::INFINITY),
            )
            .labelled_by(heading.id);
        ui::error_text(ui, problem.as_deref());
        ui.add_space(ui::SPACE_M);
        ui.label(ui::bold(t!("custom_status.clear_after")));
        let choices: Vec<_> = (CLEAR_AFTER.iter())
            .map(|choice| (*choice, label(*choice), ""))
            .collect();
        ui::segmented(ui, &mut open.clear_after, &choices);
        ui::footer(ui, |ui| {
            let ok = problem.is_none();
            save = ui
                .add_enabled_ui(ok, |ui| ui::primary(ui, t!("custom_status.save")))
                .inner
                .clicked()
                || (ok && submitted(ui, &field));
            cancel = ui::secondary(ui, t!("common.cancel")).clicked();
        });
    });
    if save && !cancel && !dismissed {
        let now = crate::notify::unix_now();
        let status = CustomStatus::new(&open.text, until(open.clear_after, now));
        home.set_custom_status(status);
    } else if !cancel && !dismissed {
        home.custom_status = Some(open);
    }
}

/// "25m" or "3h": how long until `until`, rounded up.
fn left(until: i64, now: i64) -> String {
    let minutes = until.saturating_sub(now).max(0).saturating_add(59) / 60;
    if minutes < 60 {
        t!("custom_status.left_minutes", count = minutes).to_string()
    } else {
        t!(
            "custom_status.left_hours",
            count = minutes.saturating_add(59) / 60
        )
        .to_string()
    }
}

/// The status as one line, with Unicode `:shortcodes:` replaced, for the member
/// list and the user bar. Server emoji stay text: a plain label can't draw them.
pub(super) fn line(status: &CustomStatus) -> String {
    emoji::replace(&status.text, &[]).into_owned()
}

/// The status on a profile card, with the time left when it clears itself.
pub(super) fn card(ui: &mut Ui, status: &CustomStatus, now: i64) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = ui::SPACE_S;
        ui.add(Label::new(emoji::text(line(status))).wrap());
        if let Some(until) = status.until {
            let text = t!("custom_status.clears_in", left = left(until, now));
            ui.label(ui::caption(text));
            let wait = until.saturating_sub(now).clamp(1, 60).unsigned_abs();
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs(wait));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_after_choices_end_when_they_say() {
        let now = 1_000_000;
        assert_eq!(until(1800, now), Some(now + 1800));
        assert_eq!(until(NEVER, now), None);
        let midnight = until(TODAY, now).unwrap();
        assert!(midnight > now && midnight <= now + 25 * 3600);
        let end = Local.timestamp_opt(midnight, 0).single().unwrap();
        assert_eq!(end.format("%H:%M").to_string(), "00:00");
    }

    #[test]
    fn time_left_rounds_up() {
        assert_eq!(left(1, 0), "1m");
        assert_eq!(left(25 * 60, 0), "25m");
        assert_eq!(left(59 * 60 + 1, 0), "1h");
        assert_eq!(left(3 * 3600 + 60, 0), "4h");
        // `until` comes from someone else's ciphertext.
        assert!(left(i64::MAX, i64::MIN).ends_with('h'));
        assert_eq!(left(i64::MIN, i64::MAX), "0m");
    }
}
