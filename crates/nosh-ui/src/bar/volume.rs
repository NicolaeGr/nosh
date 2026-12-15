use std::cell::Cell;
use std::rc::Rc;

use gtk::prelude::*;
use gtk4 as gtk;
use nosh_core::AudioCommand;
use nosh_core::{bar_step_volume, AudioModel, Core, VOLUME_STEP};

struct State {
    volume: Cell<f64>,
    available: Cell<bool>,
}

pub struct Volume {
    button: gtk::Button,
    icon: gtk::Image,
    state: Rc<State>,
}

impl Volume {
    pub fn new(core: Rc<Core>) -> Self {
        let button = gtk::Button::new();
        button.add_css_class("square-icon");
        button.set_focus_on_click(false);

        let icon = gtk::Image::new();
        button.set_child(Some(&icon));

        let state = Rc::new(State {
            volume: Cell::new(0.0),
            available: Cell::new(false),
        });

        // DISCRETE makes GTK accumulate touchpad and high-resolution wheel
        // deltas into whole steps, so a touchpad swipe moves the volume in
        // proportion to its length instead of one step per event.
        let controller = gtk::EventControllerScroll::new(
            gtk::EventControllerScrollFlags::VERTICAL | gtk::EventControllerScrollFlags::DISCRETE,
        );
        let scroll_state = Rc::clone(&state);
        controller.connect_scroll(move |_, _, dy| {
            if !scroll_state.available.get() {
                return gtk::glib::Propagation::Proceed;
            }

            let Some(delta) = scroll_delta(dy) else {
                return gtk::glib::Propagation::Proceed;
            };

            let current = scroll_state.volume.get();
            if let Some(target) = bar_step_volume(current, delta) {
                let step = target - current;
                if step.abs() > f64::EPSILON {
                    core.send(AudioCommand::StepVolume(step));
                    // Track the requested volume until the next render, so
                    // fast scrolling stops at the bar maximum.
                    scroll_state.volume.set(target);
                }
            }

            gtk::glib::Propagation::Stop
        });
        button.add_controller(controller);

        let widget = Self {
            button,
            icon,
            state,
        };
        widget.render(&AudioModel::default());
        widget
    }

    pub fn widget(&self) -> &gtk::Button {
        &self.button
    }

    pub fn render(&self, model: &AudioModel) {
        let sink = model.default_sink.as_ref();
        self.state.available.set(sink.is_some());
        self.button.set_visible(sink.is_some());

        let Some(sink) = sink else {
            return;
        };

        self.state.volume.set(sink.volume);
        self.icon.set_icon_name(Some(&sink.icon_name));
        self.button
            .set_tooltip_text(Some(&format!("Volume: {}%", percent(sink.volume))));
    }
}

/// Scrolling up raises the volume. A fast wheel may report several steps in
/// one event.
fn scroll_delta(dy: f64) -> Option<f64> {
    let steps = dy.round();
    (steps != 0.0).then_some(-steps * VOLUME_STEP)
}

fn percent(volume: f64) -> i64 {
    (volume * 100.0).floor() as i64
}

#[cfg(test)]
mod tests {
    use super::{percent, scroll_delta};
    use nosh_core::VOLUME_STEP;

    #[test]
    fn the_tooltip_floors_the_volume() {
        assert_eq!(percent(0.0), 0);
        assert_eq!(percent(0.999), 99);
        assert_eq!(percent(1.0), 100);
        assert_eq!(percent(1.25), 125);
    }

    #[test]
    fn each_whole_scroll_unit_is_one_step() {
        assert_eq!(scroll_delta(0.0), None);
        assert_eq!(scroll_delta(-1.0), Some(VOLUME_STEP));
        assert_eq!(scroll_delta(1.0), Some(-VOLUME_STEP));
        assert_eq!(scroll_delta(-3.0), Some(3.0 * VOLUME_STEP));
    }
}
