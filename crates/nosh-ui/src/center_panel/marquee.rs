//! A label that scrolls when its text does not fit.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Instant;

use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;

/// Holds the marquee at each end before it reverses, in seconds.
const MARQUEE_PAUSE: f64 = 0.8;

/// Marquee travel in logical pixels per second.
const MARQUEE_SPEED: f64 = 26.0;

/// A single-line label that scrolls back and forth when the text is wider
/// than the space it was given. The panel passes the full track title here,
/// so the text stays readable instead of being cut in the middle.
pub(super) struct Marquee {
    viewport: gtk::ScrolledWindow,
    track: gtk::Box,
    label: gtk::Label,
    offset: Cell<f64>,
    direction: Cell<f64>,
    wait: Cell<f64>,
    last: Cell<Option<Instant>>,
    centered: Cell<bool>,
    /// The frame-clock callback, present only while the text overflows and
    /// the widget is mapped. Anything else would keep the compositor busy
    /// drawing frames that never change.
    tick: RefCell<Option<gtk::TickCallbackId>>,
}

impl Marquee {
    pub(super) fn new(text: &str) -> Rc<Self> {
        let label = gtk::Label::new(Some(text));
        label.add_css_class("MediaTitle");
        label.set_xalign(0.0);
        label.set_halign(gtk::Align::Center);
        label.set_ellipsize(gtk::pango::EllipsizeMode::None);
        label.set_single_line_mode(true);

        let track = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        track.add_css_class("MediaMarqueeTrack");
        track.append(&label);

        let viewport = gtk::ScrolledWindow::new();
        viewport.add_css_class("MediaMarquee");
        // The horizontal policy is external so no scrollbar is drawn. The
        // vertical size follows the label.
        viewport.set_policy(gtk::PolicyType::External, gtk::PolicyType::Never);
        viewport.set_propagate_natural_width(false);
        viewport.set_propagate_natural_height(true);
        viewport.set_hexpand(true);
        viewport.set_child(Some(&track));

        let marquee = Rc::new(Self {
            viewport,
            track,
            label,
            offset: Cell::new(0.0),
            direction: Cell::new(1.0),
            wait: Cell::new(MARQUEE_PAUSE),
            last: Cell::new(None),
            centered: Cell::new(true),
            tick: RefCell::new(None),
        });

        // A mapped widget is the only place the animation can run, so the
        // callback starts on map and stops on unmap. The stack stashes the
        // media tab when it is not shown, which unmaps the viewport.
        {
            let weak = Rc::downgrade(&marquee);
            marquee.viewport.connect_map(move |_| {
                if let Some(marquee) = weak.upgrade() {
                    marquee.kick();
                }
            });
        }
        {
            let weak = Rc::downgrade(&marquee);
            marquee.viewport.connect_unmap(move |_| {
                if let Some(marquee) = weak.upgrade() {
                    marquee.stop();
                }
            });
        }
        marquee
    }

    /// Starts the frame callback unless it is already running. It stops on its
    /// own once the text fits, and `set_text` starts it again. An unmapped
    /// viewport has no frames to animate; mapping it kicks the marquee.
    fn kick(self: &Rc<Self>) {
        if !self.viewport.is_mapped() || self.tick.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let id = self.viewport.add_tick_callback(move |_, _| {
            let Some(marquee) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let flow = marquee.advance();
            if flow == glib::ControlFlow::Break {
                *marquee.tick.borrow_mut() = None;
            }
            flow
        });
        *self.tick.borrow_mut() = Some(id);
    }

    fn stop(&self) {
        if let Some(id) = self.tick.borrow_mut().take() {
            id.remove();
        }
    }

    pub(super) fn widget(&self) -> &gtk::ScrolledWindow {
        &self.viewport
    }

    pub(super) fn set_text(self: &Rc<Self>, text: &str) {
        if self.label.text().as_str() == text {
            return;
        }
        self.label.set_text(text);
        self.reset();
        self.kick();
    }

    fn reset(&self) {
        self.offset.set(0.0);
        self.direction.set(1.0);
        self.wait.set(MARQUEE_PAUSE);
        self.last.set(None);
        self.viewport.hadjustment().set_value(0.0);
    }

    /// Moves the text when it overflows. Returns `Break` when there is nothing
    /// left to animate, which stops the frame callback.
    fn advance(&self) -> glib::ControlFlow {
        let now = Instant::now();
        let dt = self
            .last
            .replace(Some(now))
            .map(|last| (now - last).as_secs_f64().min(0.05))
            .unwrap_or(0.0);

        let overflow = (self.track.width() - self.viewport.width()).max(0) as f64;
        if overflow < 1.0 {
            // Short titles stay centered instead of hugging the left edge.
            if !self.centered.replace(true) {
                self.label.set_halign(gtk::Align::Center);
                self.reset();
            }
            if self.offset.get() != 0.0 {
                self.offset.set(0.0);
                self.viewport.hadjustment().set_value(0.0);
            }
            return glib::ControlFlow::Break;
        }
        if self.centered.replace(false) {
            self.label.set_halign(gtk::Align::Start);
            self.reset();
        }

        if self.wait.get() > 0.0 {
            self.wait.set(self.wait.get() - dt);
            return glib::ControlFlow::Continue;
        }

        let mut offset = self.offset.get() + self.direction.get() * MARQUEE_SPEED * dt;
        if offset >= overflow {
            offset = overflow;
            self.direction.set(-1.0);
            self.wait.set(MARQUEE_PAUSE);
        } else if offset <= 0.0 {
            offset = 0.0;
            self.direction.set(1.0);
            self.wait.set(MARQUEE_PAUSE);
        }
        self.offset.set(offset);
        self.viewport.hadjustment().set_value(offset);
        glib::ControlFlow::Continue
    }
}
