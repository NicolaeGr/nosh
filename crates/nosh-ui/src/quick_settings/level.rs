//! A percentage slider that the user and a service both move.
//!
//! Only user input reaches the callback. While the user holds the knob, and
//! for a moment after, reported values wait: they lag behind the pointer, so
//! applying them would pull the knob back.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;

/// How long after the last user input a reported value may still be older
/// than that input.
const SETTLE: Duration = Duration::from_millis(300);

pub(crate) struct LevelSlider {
    inner: Rc<Inner>,
}

struct Inner {
    scale: gtk::Scale,
    value: gtk::Label,
    /// Values from here on are marked as over-amplified.
    overamp_from: Option<f64>,
    hold: Hold,
    settle: RefCell<Option<glib::SourceId>>,
}

/// Decides whether a reported value may move the knob.
#[derive(Default)]
struct Hold {
    pressed: Cell<bool>,
    settling: Cell<bool>,
    waiting: Cell<Option<f64>>,
}

impl Hold {
    fn active(&self) -> bool {
        self.pressed.get() || self.settling.get()
    }

    /// The value to show now, or `None` to keep it for later.
    fn report(&self, percent: f64) -> Option<f64> {
        if self.active() {
            self.waiting.set(Some(percent));
            return None;
        }
        Some(percent)
    }

    /// The settle time is over. Returns the value that waited.
    fn settled(&self) -> Option<f64> {
        self.settling.set(false);
        if self.active() {
            return None;
        }
        self.waiting.take()
    }

    fn reset(&self) {
        self.pressed.set(false);
        self.settling.set(false);
        self.waiting.set(None);
    }
}

impl LevelSlider {
    /// `max` is in percent. `on_change` gets whole percentages.
    pub fn new(max: f64, overamp_from: Option<f64>, on_change: impl Fn(f64) + 'static) -> Self {
        let scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, max, 1.0);
        scale.add_css_class("QuickSlider");
        scale.set_draw_value(false);
        scale.set_hexpand(true);

        let value = gtk::Label::new(Some("0%"));
        value.add_css_class("SliderValue");
        value.set_width_chars(4);
        value.set_xalign(1.0);

        let inner = Rc::new(Inner {
            scale,
            value,
            overamp_from,
            hold: Hold::default(),
            settle: RefCell::new(None),
        });

        let weak = Rc::downgrade(&inner);
        inner.scale.connect_change_value(move |_, _, value| {
            if let Some(inner) = weak.upgrade() {
                let percent = value.clamp(0.0, max).round();
                inner.decorate(percent);
                inner.start_settling();
                on_change(percent);
            }
            glib::Propagation::Proceed
        });

        // The scale's own gesture claims the pointer, so watch the raw events.
        let events = gtk::EventControllerLegacy::new();
        events.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(&inner);
        events.connect_event(move |_, event| {
            if let Some(inner) = weak.upgrade() {
                match event.event_type() {
                    gdk::EventType::ButtonPress | gdk::EventType::TouchBegin => {
                        inner.hold.pressed.set(true);
                    }
                    gdk::EventType::ButtonRelease
                    | gdk::EventType::TouchEnd
                    | gdk::EventType::TouchCancel
                    | gdk::EventType::GrabBroken => inner.release(),
                    _ => {}
                }
            }
            glib::Propagation::Proceed
        });
        inner.scale.add_controller(events);

        // Closing the panel mid-drag swallows the release.
        let weak = Rc::downgrade(&inner);
        inner.scale.connect_unmap(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.release();
            }
        });

        Self { inner }
    }

    pub fn scale(&self) -> &gtk::Scale {
        &self.inner.scale
    }

    pub fn value_label(&self) -> &gtk::Label {
        &self.inner.value
    }

    /// Show the value a service reported.
    pub fn report(&self, percent: f64) {
        if let Some(percent) = self.inner.hold.report(percent) {
            self.inner.show(percent);
        }
    }

    /// Show that there is nothing to control.
    pub fn clear(&self) {
        self.inner.cancel_settling();
        self.inner.hold.reset();
        self.inner.show(0.0);
        self.inner.value.set_text("—");
    }
}

impl Inner {
    fn show(&self, percent: f64) {
        self.scale.set_value(percent.round());
        self.decorate(percent);
    }

    fn decorate(&self, percent: f64) {
        self.value.set_text(&percent_text(percent));
        if self
            .overamp_from
            .is_some_and(|from| percent.round() >= from)
        {
            self.scale.add_css_class("overamp");
        } else {
            self.scale.remove_css_class("overamp");
        }
    }

    fn release(self: &Rc<Self>) {
        if self.hold.pressed.replace(false) {
            self.start_settling();
        }
    }

    fn cancel_settling(&self) {
        if let Some(source) = self.settle.borrow_mut().take() {
            source.remove();
        }
    }

    fn start_settling(self: &Rc<Self>) {
        self.cancel_settling();
        self.hold.settling.set(true);
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_local_once(SETTLE, move || {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            inner.settle.borrow_mut().take();
            if let Some(percent) = inner.hold.settled() {
                inner.show(percent);
            }
        });
        *self.settle.borrow_mut() = Some(source);
    }
}

pub(crate) fn percent_text(percent: f64) -> String {
    format!("{:.0}%", percent.max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentages_are_whole_numbers() {
        assert_eq!(percent_text(0.0), "0%");
        assert_eq!(percent_text(42.4), "42%");
        assert_eq!(percent_text(42.6), "43%");
        assert_eq!(percent_text(-4.0), "0%");
        assert_eq!(percent_text(100.0), "100%");
        assert_eq!(percent_text(101.0), "101%");
        assert_eq!(percent_text(140.0), "140%");
    }

    #[test]
    fn reported_values_wait_while_the_knob_is_held() {
        let hold = Hold::default();
        assert_eq!(hold.report(10.0), Some(10.0));

        hold.pressed.set(true);
        hold.settling.set(true);
        assert_eq!(hold.report(20.0), None);
        // A pause in the middle of a drag does not let go.
        assert_eq!(hold.settled(), None);
        assert_eq!(hold.report(30.0), None);

        hold.pressed.set(false);
        hold.settling.set(true);
        assert_eq!(hold.report(40.0), None);
        assert_eq!(hold.settled(), Some(40.0));
        assert_eq!(hold.settled(), None);
        assert_eq!(hold.report(50.0), Some(50.0));
    }
}
