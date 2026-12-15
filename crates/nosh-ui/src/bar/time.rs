use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;

const TIME_FORMAT: &str = "%H:%M";
const DATE_FORMAT: &str = "%A, %B %e";

/// The clock button and its label. The centre panel measures the label when
/// the island grows into the clock tab.
pub struct Clock {
    button: gtk::Button,
    label: gtk::Label,
}

impl Clock {
    pub fn new() -> Self {
        let button = gtk::Button::new();
        button.add_css_class("Time");
        button.add_css_class("TimeButton");
        button.set_focus_on_click(false);

        let label = gtk::Label::new(None);
        label.add_css_class("TimeLabel");
        label.set_hexpand(true);
        button.set_child(Some(&label));
        update(&label);
        arm(label.downgrade());

        Self { button, label }
    }

    pub fn button(&self) -> &gtk::Button {
        &self.button
    }

    pub fn label(&self) -> &gtk::Label {
        &self.label
    }
}

/// The current time in the bar format, used as the collapsed clock text.
pub fn now_text() -> String {
    glib::DateTime::now_local()
        .and_then(|now| now.format(TIME_FORMAT))
        .map(|text| text.to_string())
        .unwrap_or_default()
}

/// The longest the clock sleeps between checks. GLib timers run on the
/// monotonic clock, which stops during suspend, so a single wait to the next
/// minute would leave a stale time on screen for up to a minute after resume.
/// Capping the wait bounds that, and `update` only touches the label when the
/// text changes, so the extra checks cost a wakeup and nothing more.
const MAX_WAIT_MS: u64 = 5_000;

/// Waits until the next minute boundary, or `MAX_WAIT_MS` if that is sooner,
/// instead of ticking every second. The label only shows minutes, and a timer
/// that fires while the shell is idle is the main reason an otherwise quiet
/// desktop logs wakeups.
fn arm(weak: glib::WeakRef<gtk::Label>) {
    let delay = glib::DateTime::now_local()
        .map(|now| delay_ms(now.second(), now.microsecond()))
        .unwrap_or(MAX_WAIT_MS);
    glib::timeout_add_local_once(Duration::from_millis(delay), move || {
        let Some(label) = weak.upgrade() else {
            return;
        };
        update(&label);
        arm(label.downgrade());
    });
}

/// Milliseconds from `second`.`microsecond` past the minute to just after the
/// next minute, capped at `MAX_WAIT_MS`. The small margin makes sure the timer
/// lands in the new minute rather than a moment before it.
fn delay_ms(second: i32, microsecond: i32) -> u64 {
    const MARGIN_MS: u64 = 20;
    let elapsed = second.clamp(0, 59) as u64 * 1_000 + microsecond.clamp(0, 999_999) as u64 / 1_000;
    (60_000 - elapsed + MARGIN_MS).min(MAX_WAIT_MS)
}

fn update(label: &gtk::Label) {
    let Ok(now) = glib::DateTime::now_local() else {
        return;
    };

    if let Ok(time) = now.format(TIME_FORMAT) {
        if label.text().as_str() != time.as_str() {
            label.set_label(&time);
        }
    }
    if let Ok(date) = now.format(DATE_FORMAT) {
        if label.tooltip_text().as_deref() != Some(date.as_str()) {
            label.set_tooltip_text(Some(&date));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_until_just_after_the_next_minute() {
        assert_eq!(delay_ms(58, 500_000), 1_520);
        assert_eq!(delay_ms(59, 999_999), 21);
    }

    #[test]
    fn caps_the_wait_so_a_resume_is_noticed() {
        assert_eq!(delay_ms(0, 0), MAX_WAIT_MS);
        assert_eq!(delay_ms(30, 0), MAX_WAIT_MS);
    }

    #[test]
    fn clamps_out_of_range_input() {
        assert_eq!(delay_ms(60, 0), 1_020);
        assert_eq!(delay_ms(-1, -1), MAX_WAIT_MS);
    }
}
