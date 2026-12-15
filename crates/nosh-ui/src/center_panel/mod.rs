//! The centre island panel: notifications, calendar, room temperatures, and
//! media.
//!
//! The panel is a transparent overlay window with a single card. The card
//! starts at the measured centre island, grows to the panel size with an
//! overshoot, and shrinks back before the window is hidden. The clock label
//! stays pinned to the card's left edge and the media label to its right edge,
//! so they travel to opposite corners while the card grows.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use nosh_core::{Core, FeedCard, FeedPoint, FeedSnapshot, MediaModel, Notification, Urgency};

use crate::notifications::{format_time, set_body_markup, NotificationHistory};
use nosh_core::{MediaCommand, PanelFeedCommand};

/// Panel size in logical pixels. The stylesheet uses a 12px root font. The
/// calendar tab is wider than the media tab.
const CALENDAR_WIDTH: i32 = 48 * 12;
const MEDIA_WIDTH: i32 = 32 * 12;
const PANEL_HEIGHT: i32 = 29 * 12;
/// Cover art keeps its own aspect ratio inside this box. The width matches
/// the media page minus its horizontal padding.
const ART_MAX_WIDTH: i32 = MEDIA_WIDTH - 2 * 15;
const ART_MAX_HEIGHT: i32 = 168;
const ART_MIN_HEIGHT: i32 = 132;
/// Square placeholder when no player supplies art.
const ART_SQUARE: i32 = 168;
/// Players publish the art URL before they finish writing the file, so a
/// failed read is retried once a second for this many ticks.
const ART_RETRIES: u8 = 10;
/// How far past now a feed point may be stamped and still be drawn.
const FUTURE_TOLERANCE: Duration = Duration::from_secs(60);
/// The browser art fallback accepts files modified this close to the track
/// change, which covers the browser writing the image just before it reports
/// the new track.
const ART_STALE_TOLERANCE: Duration = Duration::from_secs(3);
const OPEN_SECONDS: f64 = 0.36;
const CLOSE_SECONDS: f64 = 0.24;
const TAB_SECONDS: f64 = 0.28;
/// Grace period before a hover-opened panel closes when the pointer leaves.
const HOVER_CLOSE_MS: u64 = 450;
/// Distance from the card's top corners to the clock and media labels.
const HEADER_INSET: i32 = 12;
/// Padding inside the header buttons, matching the stylesheet.
const HEADER_PAD_X: i32 = 3;
const HEADER_PAD_Y: i32 = 2;
/// Side of a calendar day cell, matching 1.75em at the 12px root font.
const DAY_CELL: i32 = 21;

/// The calendar column keeps one third of the panel content width. The panel
/// padding and divider take the rest.
const CALENDAR_COLUMN_WIDTH: i32 = 176;
/// Cards that fit in the calendar column.
const FEED_CARDS: usize = 3;
/// The graph fills what the calendar column leaves below the cards: about
/// 55px in a five-row month and 35px in a six-row one. Below this it would
/// be unreadable.
const GRAPH_MIN_HEIGHT: i32 = 24;
/// Room on the graph's right for the min and max labels.
const GRAPH_GUTTER: f64 = 24.0;
/// Keeps the line from reaching the graph's top and bottom edges.
const GRAPH_PAD_Y: f64 = 3.0;
/// The smallest value span the graph scales to, so noise on a steady reading
/// stays a nearly flat line.
const GRAPH_MIN_SPAN: f64 = 0.5;

/// Which tab the panel shows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Calendar,
    Media,
}

/// One widget rectangle in monitor coordinates.
#[derive(Clone, Copy)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// The pieces of the centre island the panel animation starts from.
#[derive(Clone, Copy)]
pub struct Geometry {
    pub island: Rect,
    pub clock: Rect,
    pub media: Rect,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Closed,
    Opening,
    Open,
    Closing,
}

/// The collapsed margins, restored at the end of the close animation.
#[derive(Clone, Copy)]
struct Collapsed {
    width: i32,
    height: i32,
    clock_start: i32,
    clock_top: i32,
    media_end: i32,
    media_top: i32,
}

pub struct CenterPanelWindow {
    inner: Rc<Inner>,
}

struct Inner {
    core: Rc<Core>,
    window: gtk::ApplicationWindow,
    card: gtk::Overlay,
    viewport: gtk::ScrolledWindow,
    content: gtk::Box,
    clock: gtk::Button,
    clock_label: gtk::Label,
    media: gtk::Button,
    media_label: gtk::Label,
    stack: gtk::Stack,
    calendar: Rc<CalendarView>,
    media_view: Rc<MediaView>,
    notifications_view: Rc<NotificationsView>,
    state: Cell<State>,
    generation: Cell<u64>,
    collapsed: Cell<Collapsed>,
    hover_close: Cell<bool>,
    leave_timer: RefCell<Option<glib::SourceId>>,
    /// The one-second panel clock, armed only while the panel is on screen.
    clock_timer: RefCell<Option<glib::SourceId>>,
    restore: RefCell<Option<Box<dyn Fn()>>>,
}

impl CenterPanelWindow {
    pub fn new(app: &gtk::Application, core: Rc<Core>, history: Rc<NotificationHistory>) -> Self {
        let window = gtk::ApplicationWindow::new(app);
        window.set_decorated(false);
        window.init_layer_shell();
        window.set_namespace(Some("nosh-center-panel"));
        window.set_layer(Layer::Overlay);
        window.set_exclusive_zone(-1);
        window.set_keyboard_mode(KeyboardMode::Exclusive);
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            window.set_anchor(edge, true);
        }
        window.add_css_class("CenterPanel");
        window.set_visible(false);

        let background = gtk::Box::new(gtk::Orientation::Vertical, 0);
        background.add_css_class("CenterPanelBackground");
        background.set_hexpand(true);
        background.set_vexpand(true);

        let (clock_label, clock) = header_button(None);
        clock_label.set_text("");
        clock_label.add_css_class("CenterPanelClockLabel");
        clock.add_css_class("CenterPanelClock");
        let (media_label, media) = header_button(Some("audio-x-generic-symbolic"));
        media_label.add_css_class("CenterPanelMediaLabel");
        media_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        media_label.set_max_width_chars(28);
        media.add_css_class("CenterPanelMedia");
        media.set_visible(false);

        clock.set_halign(gtk::Align::Start);
        clock.set_valign(gtk::Align::Start);
        clock.set_can_target(false);
        media.set_halign(gtk::Align::End);
        media.set_valign(gtk::Align::Start);
        media.set_can_target(false);

        let (content, stack, calendar, media_view, notifications_view) =
            build_content(Rc::clone(&core), history);
        content.set_can_target(false);

        let viewport = gtk::ScrolledWindow::new();
        viewport.add_css_class("CenterPanelViewport");
        // External policies keep the scrolled window's minimum size at zero,
        // so the card can start at the island size. The viewport still clips.
        viewport.set_policy(gtk::PolicyType::External, gtk::PolicyType::External);
        viewport.set_propagate_natural_width(false);
        viewport.set_propagate_natural_height(false);
        viewport.set_hexpand(true);
        viewport.set_vexpand(true);
        viewport.set_child(Some(&content));

        let card = gtk::Overlay::new();
        card.add_css_class("CenterPanelCard");
        card.set_halign(gtk::Align::Center);
        card.set_valign(gtk::Align::Start);
        card.set_hexpand(false);
        card.set_vexpand(false);
        card.set_size_request(1, 1);
        card.set_child(Some(&viewport));
        card.add_overlay(&clock);
        card.add_overlay(&media);

        background.append(&card);
        window.set_child(Some(&background));

        let inner = Rc::new(Inner {
            core,
            window,
            card,
            viewport,
            content,
            clock,
            clock_label,
            media,
            media_label,
            stack,
            calendar,
            media_view,
            notifications_view,
            state: Cell::new(State::Closed),
            generation: Cell::new(0),
            collapsed: Cell::new(Collapsed {
                width: 1,
                height: 1,
                clock_start: 0,
                clock_top: 0,
                media_end: 0,
                media_top: 0,
            }),
            hover_close: Cell::new(false),
            leave_timer: RefCell::new(None),
            clock_timer: RefCell::new(None),
            restore: RefCell::new(None),
        });

        {
            let inner = Rc::clone(&inner);
            let clock = inner.clock.clone();
            clock.connect_clicked(move |_| show_tab(&inner, Tab::Calendar));
        }
        {
            let inner = Rc::clone(&inner);
            let media = inner.media.clone();
            media.connect_clicked(move |_| show_tab(&inner, Tab::Media));
        }

        let click = gtk::GestureClick::new();
        {
            let background = background.clone();
            let inner = Rc::clone(&inner);
            click.connect_pressed(move |_, _, x, y| {
                let target: gtk::Widget = background.clone().upcast();
                if target.pick(x, y, gtk::PickFlags::DEFAULT).as_ref() == Some(&target) {
                    close_window(&inner);
                }
            });
        }
        background.add_controller(click);

        let keys = gtk::EventControllerKey::new();
        {
            let inner = Rc::clone(&inner);
            keys.connect_key_pressed(move |_, key, _, _| {
                if key == gdk::Key::Escape {
                    close_window(&inner);
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            });
        }
        inner.window.add_controller(keys);

        let motion = gtk::EventControllerMotion::new();
        {
            let inner = Rc::clone(&inner);
            motion.connect_enter(move |_, _, _| cancel_leave(&inner));
        }
        {
            let inner = Rc::clone(&inner);
            motion.connect_leave(move |_| schedule_hover_close(&inner));
        }
        inner.card.add_controller(motion);

        Self { inner }
    }

    pub fn is_open(&self) -> bool {
        self.inner.state.get() != State::Closed
    }

    /// Closes without the animation. Used when the session locks: the lock
    /// can stop the frame clock of covered surfaces, and an animated close
    /// would then never finish.
    pub fn close_now(&self) {
        let inner = &self.inner;
        match inner.state.get() {
            State::Closed => return,
            // Already told the panel feed; just cancel the animation.
            State::Closing => inner.generation.set(inner.generation.get().wrapping_add(1)),
            _ => {
                begin_close(inner);
            }
        }
        finish_close(inner);
    }

    /// Shows the panel feed section. `None` means the script is not running.
    pub fn set_feed(&self, snapshot: Option<&FeedSnapshot>) {
        self.inner.calendar.set_feed(snapshot);
    }

    /// Rebuilds the notification list after the history changed.
    pub fn refresh_notifications(&self) {
        self.inner.notifications_view.refresh();
    }

    /// Updates the media tab and the header label. When the player stops, the
    /// media header hides and an open media tab falls back to the calendar.
    pub fn set_media(&self, model: &MediaModel) {
        self.inner.media_view.render(model);
        if model.is_active() {
            self.inner.media_label.set_text(&model.title);
            self.inner.media.set_tooltip_text(Some(&format!(
                "{} \u{b7} {}",
                model.title,
                model.subtitle()
            )));
            self.inner.media.set_visible(true);
        } else {
            self.inner.media_label.set_text("");
            self.inner.media.set_tooltip_text(None);
            self.inner.media.set_visible(false);
        }

        let open_media = self.inner.stack.visible_child_name().as_deref() == Some("media");
        if !model.is_active() && open_media && self.inner.state.get() == State::Open {
            show_tab(&self.inner, Tab::Calendar);
        }
    }

    /// Opens the panel from `geometry`, the centre island in monitor coordinates.
    ///
    /// `restore` runs after the close animation has finished. The caller uses
    /// it to bring the real island back.
    pub fn open(
        &self,
        monitor: Option<&gdk::Monitor>,
        geometry: Geometry,
        clock_text: &str,
        tab: Tab,
        hover: bool,
        restore: impl Fn() + 'static,
    ) -> bool {
        if self.inner.state.get() != State::Closed {
            return false;
        }

        let island = geometry.island;
        let width = island.width.max(1);
        let height = island.height.max(1);
        let collapsed = Collapsed {
            width,
            height,
            clock_start: (geometry.clock.x - island.x - HEADER_PAD_X).max(0),
            clock_top: (geometry.clock.y - island.y - HEADER_PAD_Y).max(0),
            media_end: (island.x + island.width - geometry.media.x - geometry.media.width).max(0),
            media_top: (geometry.media.y - island.y - HEADER_PAD_Y).max(0),
        };
        self.inner.collapsed.set(collapsed);

        if let Some(monitor) = monitor {
            self.inner.window.set_monitor(Some(monitor));
        }

        self.inner.card.set_margin_top(island.y.max(0));
        self.inner.card.set_size_request(width, height);
        self.inner.clock.set_margin_start(collapsed.clock_start);
        self.inner.clock.set_margin_top(collapsed.clock_top);
        self.inner.media.set_margin_end(collapsed.media_end);
        self.inner.media.set_margin_top(collapsed.media_top);
        self.inner.clock_label.set_text(clock_text);
        self.inner.content.set_opacity(0.0);
        self.inner.content.set_can_target(false);
        self.inner.clock.set_can_target(false);
        self.inner.media.set_can_target(false);
        self.inner.clock.remove_css_class("is-active");
        self.inner.media.remove_css_class("is-active");
        self.inner.clock.add_css_class("is-open");
        self.inner.media.add_css_class("is-open");
        self.inner.stack.set_visible_child_name(tab_name(tab));
        self.inner.calendar.render();
        self.inner.core.send(PanelFeedCommand::Opened);
        self.inner.notifications_view.refresh();
        *self.inner.restore.borrow_mut() = Some(Box::new(restore));

        self.inner.state.set(State::Opening);
        self.inner.hover_close.set(hover);
        let generation = self.inner.generation.get().wrapping_add(1);
        self.inner.generation.set(generation);
        arm_clock(&self.inner);

        self.inner.window.present();
        self.inner.viewport.grab_focus();
        animate_open(Rc::clone(&self.inner), width, height, tab, generation);
        true
    }
}

/// Arms the one-second clock. The panel closes and restores the real island
/// when it is done, so nothing here is needed while it is hidden and the bar
/// carries its own clock.
fn arm_clock(inner: &Rc<Inner>) {
    if inner.clock_timer.borrow().is_some() {
        return;
    }
    let weak = Rc::downgrade(inner);
    let source = glib::timeout_add_seconds_local(1, move || {
        let Some(inner) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        if inner.clock_label.parent().is_none() || inner.state.get() == State::Closed {
            *inner.clock_timer.borrow_mut() = None;
            return glib::ControlFlow::Break;
        }
        refresh_clock(&inner);
        glib::ControlFlow::Continue
    });
    *inner.clock_timer.borrow_mut() = Some(source);
}

fn refresh_clock(inner: &Inner) {
    let text = crate::bar::time::now_text();
    if inner.clock_label.text().as_str() != text {
        inner.clock_label.set_text(&text);
    }
    inner.media_view.advance();
}

fn cancel_leave(inner: &Rc<Inner>) {
    if let Some(source) = inner.leave_timer.borrow_mut().take() {
        source.remove();
    }
}

/// Waits out a short grace period before closing, so a shrinking card does not
/// close the panel while the pointer travels to the other tab.
fn schedule_hover_close(inner: &Rc<Inner>) {
    if !inner.hover_close.get() || matches!(inner.state.get(), State::Closed | State::Closing) {
        return;
    }
    cancel_leave(inner);
    let weak = Rc::downgrade(inner);
    let source = glib::timeout_add_local(
        std::time::Duration::from_millis(HOVER_CLOSE_MS),
        move || {
            let Some(inner) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            *inner.leave_timer.borrow_mut() = None;
            if inner.hover_close.get()
                && !matches!(inner.state.get(), State::Closed | State::Closing)
            {
                close_window(&inner);
            }
            glib::ControlFlow::Break
        },
    );
    *inner.leave_timer.borrow_mut() = Some(source);
}

fn close_window(inner: &Rc<Inner>) {
    if matches!(inner.state.get(), State::Closed | State::Closing) {
        return;
    }

    let from_width = inner.card.width().max(1);
    let from_height = inner.card.height().max(1);
    let from_clock_start = inner.clock.margin_start();
    let from_clock_top = inner.clock.margin_top();
    let from_media_end = inner.media.margin_end();
    let from_media_top = inner.media.margin_top();
    let collapsed = inner.collapsed.get();

    let generation = begin_close(inner);
    let start = Instant::now();
    let window = inner.window.clone();
    let inner = Rc::clone(inner);
    window.add_tick_callback(move |_, _| {
        if inner.generation.get() != generation {
            return glib::ControlFlow::Break;
        }

        let t = (start.elapsed().as_secs_f64() / CLOSE_SECONDS).clamp(0.0, 1.0);
        let eased = ease_in_cubic(t);
        inner.card.set_size_request(
            lerp(from_width, collapsed.width, eased),
            lerp(from_height, collapsed.height, eased),
        );
        inner
            .clock
            .set_margin_start(lerp(from_clock_start, collapsed.clock_start, eased));
        inner
            .clock
            .set_margin_top(lerp(from_clock_top, collapsed.clock_top, eased));
        inner
            .media
            .set_margin_end(lerp(from_media_end, collapsed.media_end, eased));
        inner
            .media
            .set_margin_top(lerp(from_media_top, collapsed.media_top, eased));

        let hidden = (t / 0.6).clamp(0.0, 1.0);
        inner.content.set_opacity(1.0 - hidden);

        if t >= 1.0 {
            finish_close(&inner);
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
}

/// Starts a close: stops input, tells the panel feed, and cancels any
/// running animation. Returns the new animation generation.
fn begin_close(inner: &Rc<Inner>) -> u64 {
    inner.state.set(State::Closing);
    inner.core.send(PanelFeedCommand::Closed);
    inner.content.set_can_target(false);
    inner.clock.set_can_target(false);
    inner.media.set_can_target(false);
    inner.clock.remove_css_class("is-active");
    inner.media.remove_css_class("is-active");
    inner.clock.remove_css_class("is-open");
    inner.media.remove_css_class("is-open");
    cancel_leave(inner);
    let generation = inner.generation.get().wrapping_add(1);
    inner.generation.set(generation);
    generation
}

/// Hides the window and brings the bar island back. `open` sets the card
/// geometry again, so nothing else needs resetting here.
fn finish_close(inner: &Rc<Inner>) {
    inner.window.set_visible(false);
    inner.state.set(State::Closed);
    inner.hover_close.set(false);
    inner.media_view.set_visible(false);
    let restore = inner.restore.borrow_mut().take();
    if let Some(restore) = restore {
        restore();
    }
}

fn animate_open(inner: Rc<Inner>, from_width: i32, from_height: i32, tab: Tab, generation: u64) {
    let collapsed = inner.collapsed.get();
    let start = Instant::now();
    let window = inner.window.clone();
    window.add_tick_callback(move |_, _| {
        if inner.generation.get() != generation {
            return glib::ControlFlow::Break;
        }

        let t = (start.elapsed().as_secs_f64() / OPEN_SECONDS).clamp(0.0, 1.0);
        let eased = ease_out_back(t);
        let (to_width, to_height) = panel_size(tab);
        inner.card.set_size_request(
            lerp(from_width, to_width, eased),
            lerp(from_height, to_height, eased),
        );
        inner
            .clock
            .set_margin_start(lerp(collapsed.clock_start, HEADER_INSET, eased));
        inner
            .clock
            .set_margin_top(lerp(collapsed.clock_top, HEADER_INSET, eased));
        inner
            .media
            .set_margin_end(lerp(collapsed.media_end, HEADER_INSET, eased));
        inner
            .media
            .set_margin_top(lerp(collapsed.media_top, HEADER_INSET, eased));

        let revealed = ((t - 0.42) / 0.58).clamp(0.0, 1.0);
        inner.content.set_opacity(revealed);

        if t >= 1.0 {
            let (to_width, to_height) = panel_size(tab);
            inner.card.set_size_request(to_width, to_height);
            inner.clock.set_margin_start(HEADER_INSET);
            inner.clock.set_margin_top(HEADER_INSET);
            inner.media.set_margin_end(HEADER_INSET);
            inner.media.set_margin_top(HEADER_INSET);
            inner.content.set_opacity(1.0);
            inner.content.set_can_target(true);
            inner.clock.set_can_target(true);
            inner.media.set_can_target(true);
            inner.state.set(State::Open);
            show_tab(&inner, tab);
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
}

fn show_tab(inner: &Rc<Inner>, tab: Tab) {
    if inner.state.get() != State::Open {
        return;
    }
    let name = tab_name(tab);
    let changed = inner.stack.visible_child_name().as_deref() != Some(name);
    inner.stack.set_visible_child_name(name);
    for (button, active) in [
        (&inner.clock, tab == Tab::Calendar),
        (&inner.media, tab == Tab::Media),
    ] {
        if active {
            button.add_css_class("is-active");
        } else {
            button.remove_css_class("is-active");
        }
    }

    inner.media_view.set_visible(tab == Tab::Media);

    if !changed {
        return;
    }

    let (to_width, to_height) = panel_size(tab);
    let from_width = inner.card.width().max(1);
    let from_height = inner.card.height().max(1);
    if from_width == to_width && from_height == to_height {
        return;
    }

    let generation = inner.generation.get().wrapping_add(1);
    inner.generation.set(generation);
    animate_resize(
        Rc::clone(inner),
        from_width,
        from_height,
        to_width,
        to_height,
        generation,
    );
}

fn panel_size(tab: Tab) -> (i32, i32) {
    match tab {
        Tab::Calendar => (CALENDAR_WIDTH, PANEL_HEIGHT),
        Tab::Media => (MEDIA_WIDTH, PANEL_HEIGHT),
    }
}

fn animate_resize(
    inner: Rc<Inner>,
    from_width: i32,
    from_height: i32,
    to_width: i32,
    to_height: i32,
    generation: u64,
) {
    let start = Instant::now();
    let window = inner.window.clone();
    window.add_tick_callback(move |_, _| {
        if inner.generation.get() != generation {
            return glib::ControlFlow::Break;
        }

        let t = (start.elapsed().as_secs_f64() / TAB_SECONDS).clamp(0.0, 1.0);
        let eased = ease_out_back(t);
        inner.card.set_size_request(
            lerp(from_width, to_width, eased),
            lerp(from_height, to_height, eased),
        );

        if t >= 1.0 {
            inner.card.set_size_request(to_width, to_height);
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
}

fn tab_name(tab: Tab) -> &'static str {
    match tab {
        Tab::Calendar => "calendar",
        Tab::Media => "media",
    }
}

/// Builds one of the two clickable labels that sit above the panel content.
fn header_button(icon_name: Option<&str>) -> (gtk::Label, gtk::Button) {
    let button = gtk::Button::new();
    button.add_css_class("CenterPanelHeaderButton");
    button.set_focus_on_click(false);

    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    if let Some(icon_name) = icon_name {
        let icon = gtk::Image::from_icon_name(icon_name);
        icon.add_css_class("CenterPanelMediaIcon");
        row.append(&icon);
    }
    let label = gtk::Label::new(None);
    row.append(&label);
    button.set_child(Some(&row));
    (label, button)
}

fn lerp(from: i32, to: i32, progress: f64) -> i32 {
    (from as f64 + (to - from) as f64 * progress)
        .round()
        .max(0.0) as i32
}

fn ease_out_back(t: f64) -> f64 {
    const C1: f64 = 1.70158;
    const C3: f64 = C1 + 1.0;
    1.0 + C3 * (t - 1.0).powi(3) + C1 * (t - 1.0).powi(2)
}

fn ease_in_cubic(t: f64) -> f64 {
    t * t * t
}

fn build_content(
    core: Rc<Core>,
    history: Rc<NotificationHistory>,
) -> (
    gtk::Box,
    gtk::Stack,
    Rc<CalendarView>,
    Rc<MediaView>,
    Rc<NotificationsView>,
) {
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.add_css_class("CenterPanelContent");
    content.set_hexpand(true);
    content.set_vexpand(true);

    let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    header.add_css_class("CenterPanelDateRow");
    let date = gtk::Label::new(None);
    date.add_css_class("CenterPanelDate");
    date.set_xalign(0.0);
    date.set_hexpand(true);
    header.append(&date);
    content.append(&header);

    let calendar = CalendarView::new(date);
    let media_view = MediaView::new(core);
    let notifications_view = NotificationsView::new(history);

    let stack = gtk::Stack::new();
    stack.add_css_class("CenterPanelStack");
    stack.set_hhomogeneous(false);
    stack.set_vhomogeneous(false);
    stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    stack.set_transition_duration(180);
    stack.set_vexpand(true);
    stack.add_named(
        &build_calendar_page(&notifications_view, &calendar),
        Some("calendar"),
    );
    stack.add_named(media_view.widget(), Some("media"));
    content.append(&stack);

    (content, stack, calendar, media_view, notifications_view)
}

fn build_calendar_page(
    notifications: &Rc<NotificationsView>,
    calendar: &Rc<CalendarView>,
) -> gtk::Box {
    let columns = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    columns.add_css_class("CenterPanelColumns");
    columns.set_vexpand(true);
    notifications.widget().set_hexpand(true);
    columns.append(notifications.widget());

    let divider = gtk::Box::new(gtk::Orientation::Vertical, 0);
    divider.add_css_class("CenterPanelDivider");
    divider.set_size_request(1, -1);
    divider.set_vexpand(true);
    columns.append(&divider);

    calendar.widget().set_hexpand(false);
    calendar
        .widget()
        .set_size_request(CALENDAR_COLUMN_WIDTH, -1);
    columns.append(calendar.widget());
    columns
}

/// The notifications column: a count, a scrolling list grouped by urgency,
/// and a clear-all action.
struct NotificationsView {
    root: gtk::Box,
    count: gtk::Label,
    list: gtk::Box,
    clear: gtk::Button,
    history: Rc<NotificationHistory>,
}

impl NotificationsView {
    fn new(history: Rc<NotificationHistory>) -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.add_css_class("CenterPanelNotifications");
        root.set_hexpand(true);
        root.set_vexpand(true);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let title = section_title("Notifications");
        title.set_hexpand(true);
        let count = gtk::Label::new(Some("0"));
        count.add_css_class("CenterPanelSectionCount");
        count.set_valign(gtk::Align::Center);
        header.append(&title);
        header.append(&count);
        root.append(&header);

        let list = gtk::Box::new(gtk::Orientation::Vertical, 6);
        list.add_css_class("CenterPanelNotificationList");
        list.set_vexpand(true);

        let scroller = gtk::ScrolledWindow::new();
        scroller.add_css_class("CenterPanelNotificationScroll");
        scroller.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scroller.set_propagate_natural_height(false);
        scroller.set_vexpand(true);
        scroller.set_child(Some(&list));
        root.append(&scroller);

        let clear = gtk::Button::with_label("Clear all");
        clear.add_css_class("CenterPanelClearAll");
        clear.set_focus_on_click(false);
        clear.set_halign(gtk::Align::End);
        root.append(&clear);

        let view = Rc::new(Self {
            root,
            count,
            list,
            clear,
            history,
        });
        let weak = Rc::downgrade(&view);
        view.clear.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.history.clear();
                view.refresh();
            }
        });
        view.refresh();
        view
    }

    fn widget(&self) -> &gtk::Box {
        &self.root
    }

    fn refresh(self: &Rc<Self>) {
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }

        let entries = self.history.entries();
        let count = self.history.len();
        self.count.set_text(&count.to_string());
        self.clear.set_sensitive(count > 0);

        if entries.is_empty() {
            let empty = gtk::Label::new(Some("No notifications"));
            empty.add_css_class("CenterPanelEmpty");
            empty.set_xalign(0.0);
            self.list.append(&empty);
            return;
        }

        for urgency in [Urgency::Critical, Urgency::Normal, Urgency::Low] {
            let group: Vec<&Notification> = entries
                .iter()
                .filter(|notification| notification.urgency() == urgency)
                .collect();
            if group.is_empty() {
                continue;
            }
            let heading = gtk::Label::new(Some(urgency_title(urgency)));
            heading.add_css_class("CenterPanelGroupTitle");
            heading.set_xalign(0.0);
            self.list.append(&heading);
            for notification in group {
                self.list
                    .append(&notification_row(notification, Rc::downgrade(self)));
            }
        }
    }
}

fn urgency_title(urgency: Urgency) -> &'static str {
    match urgency {
        Urgency::Critical => "Critical",
        Urgency::Normal => "Normal",
        Urgency::Low => "Low",
    }
}

fn notification_icon(notification: &Notification) -> gtk::Image {
    if let Some(path) = notification.image_path() {
        if std::path::Path::new(&path).is_file() {
            let image = gtk::Image::from_file(&path);
            image.set_pixel_size(12);
            return image;
        }
    }

    let app_icon = notification.app_icon.as_str();
    if !app_icon.is_empty() {
        let path = std::path::Path::new(app_icon);
        if path.is_absolute() && path.is_file() {
            let image = gtk::Image::from_file(path);
            image.set_pixel_size(12);
            return image;
        }
        return gtk::Image::from_icon_name(app_icon);
    }

    gtk::Image::from_icon_name("dialog-information-symbolic")
}

fn notification_row(
    notification: &Notification,
    view: std::rc::Weak<NotificationsView>,
) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Vertical, 3);
    row.add_css_class("CenterPanelNotification");
    match notification.urgency() {
        Urgency::Critical => row.add_css_class("critical"),
        Urgency::Low => row.add_css_class("low"),
        Urgency::Normal => {}
    }

    // The icon shares the first line with the sender, so the title and body
    // keep the full width of the card.
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let icon = notification_icon(notification);
    icon.add_css_class("CenterPanelNotificationIcon");
    icon.set_valign(gtk::Align::Center);

    let app = if notification.app_name.is_empty() {
        "Notification"
    } else {
        notification.app_name.as_str()
    };
    let app_label = gtk::Label::new(Some(app));
    app_label.add_css_class("CenterPanelNotificationApp");
    app_label.set_xalign(0.0);
    app_label.set_hexpand(true);
    app_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    app_label.set_lines(1);

    let time_label = gtk::Label::new(Some(&format_time(notification.time)));
    time_label.add_css_class("CenterPanelNotificationTime");

    let close = gtk::Button::new();
    close.add_css_class("CenterPanelNotificationClose");
    close.set_focus_on_click(false);
    close.set_tooltip_text(Some("Dismiss"));
    close.set_valign(gtk::Align::Center);
    let close_icon = gtk::Image::from_icon_name("window-close-symbolic");
    close.set_child(Some(&close_icon));
    let id = notification.id;
    close.connect_clicked(move |_| {
        if let Some(view) = view.upgrade() {
            view.history.remove(id);
            view.refresh();
        }
    });

    header.append(&icon);
    header.append(&app_label);
    header.append(&time_label);
    header.append(&close);
    row.append(&header);

    let title_label = gtk::Label::new(Some(&notification.summary));
    title_label.add_css_class("CenterPanelNotificationTitle");
    title_label.set_xalign(0.0);
    title_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    title_label.set_lines(1);
    row.append(&title_label);

    if !notification.body.is_empty() {
        let body_label = gtk::Label::new(None);
        body_label.add_css_class("CenterPanelNotificationBody");
        body_label.set_xalign(0.0);
        body_label.set_wrap(true);
        body_label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        body_label.set_lines(2);
        body_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        set_body_markup(&body_label, &notification.body);
        row.append(&body_label);
    }

    row
}

/// The calendar side: a working month switcher, the day grid, and the panel
/// feed's cards with a graph of the selected card's history.
struct CalendarView {
    root: gtk::Box,
    /// The date above the panel tabs. It is set on every render, so a panel
    /// opened after midnight shows the new day.
    date: gtk::Label,
    month_label: gtk::Label,
    grid_slot: gtk::Box,
    /// Hidden until the panel feed reports, so without a script the calendar
    /// column shows nothing of it.
    feed: gtk::Box,
    feed_title: gtk::Label,
    cards: gtk::Box,
    /// The card buttons, kept across snapshots so a refresh only changes
    /// their text.
    card_widgets: RefCell<Vec<FeedCardWidgets>>,
    /// Shown in the card row when the feed has no cards.
    cards_empty: gtk::Label,
    graph: Rc<FeedGraph>,
    offset: Cell<i32>,
}

impl CalendarView {
    fn new(date: gtk::Label) -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 5);
        root.add_css_class("CalendarSide");
        root.set_vexpand(true);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let previous = nav_button("go-previous-symbolic", "Previous month");
        let next = nav_button("go-next-symbolic", "Next month");
        let month_label = gtk::Label::new(None);
        month_label.add_css_class("CalendarMonth");
        month_label.set_hexpand(true);
        month_label.set_halign(gtk::Align::Center);
        month_label.set_can_target(true);
        header.append(&previous);
        header.append(&month_label);
        header.append(&next);
        root.append(&header);

        root.append(&weekday_header());

        let grid_slot = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&grid_slot);

        // The same spacing as `root`, so the section lays out as if its
        // children sat in the column directly.
        let feed = gtk::Box::new(gtk::Orientation::Vertical, 5);
        feed.add_css_class("FeedSection");
        feed.set_vexpand(true);
        feed.set_visible(false);

        let feed_title = section_title("");
        feed_title.set_margin_top(4);
        feed.append(&feed_title);

        let cards = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        cards.add_css_class("FeedRow");
        cards.set_homogeneous(true);
        feed.append(&cards);
        let cards_empty = gtk::Label::new(None);
        cards_empty.add_css_class("FeedEmpty");
        cards_empty.set_xalign(0.0);

        let graph = FeedGraph::new();
        feed.append(graph.widget());
        root.append(&feed);

        let month_click = month_label.clone();
        let view = Rc::new(Self {
            root,
            date,
            month_label,
            grid_slot,
            feed,
            feed_title,
            cards,
            card_widgets: RefCell::new(Vec::new()),
            cards_empty,
            graph,
            offset: Cell::new(0),
        });
        {
            let weak = Rc::downgrade(&view);
            let double = gtk::GestureClick::new();
            double.connect_pressed(move |_, presses, _, _| {
                if presses != 2 {
                    return;
                }
                if let Some(view) = weak.upgrade() {
                    view.offset.set(0);
                    view.render();
                }
            });
            month_click.add_controller(double);
        }
        {
            let weak = Rc::downgrade(&view);
            previous.connect_clicked(move |_| {
                if let Some(view) = weak.upgrade() {
                    view.shift(-1);
                }
            });
        }
        {
            let weak = Rc::downgrade(&view);
            next.connect_clicked(move |_| {
                if let Some(view) = weak.upgrade() {
                    view.shift(1);
                }
            });
        }
        view.render();
        view
    }

    fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// `None` means the script is not running. The selected card stays
    /// selected while it is listed, and the first card is selected otherwise.
    fn set_feed(self: &Rc<Self>, snapshot: Option<&FeedSnapshot>) {
        self.feed.set_visible(true);

        let title = snapshot.and_then(|snapshot| snapshot.title.as_deref());
        self.feed_title.set_text(title.unwrap_or_default());
        self.feed_title.set_visible(title.is_some());

        let cards = snapshot
            .map(|snapshot| &snapshot.cards[..snapshot.cards.len().min(FEED_CARDS)])
            .unwrap_or_default();
        let has_history = cards.iter().any(|card| !card.history.is_empty());
        self.graph.widget().set_visible(has_history);
        if let Some(snapshot) = snapshot {
            self.graph.set_snapshot(snapshot, cards);
        }

        if cards.is_empty() {
            for widgets in self.card_widgets.borrow_mut().drain(..) {
                self.cards.remove(&widgets.button);
            }
            let text = snapshot
                .and_then(|snapshot| snapshot.message.as_deref())
                .unwrap_or("Not Available");
            self.cards_empty.set_text(text);
            if self.cards_empty.parent().is_none() {
                self.cards.append(&self.cards_empty);
            }
            self.graph.select(None);
            return;
        }
        if self.cards_empty.parent().is_some() {
            self.cards.remove(&self.cards_empty);
        }

        let selected = self
            .graph
            .selected()
            .filter(|(id, _)| cards.iter().any(|card| &card.id == id))
            .map_or_else(|| cards[0].id.clone(), |(id, _)| id);

        let mut widgets = self.card_widgets.borrow_mut();
        while widgets.len() > cards.len() {
            if let Some(extra) = widgets.pop() {
                self.cards.remove(&extra.button);
            }
        }
        while widgets.len() < cards.len() {
            let card = FeedCardWidgets::new(self);
            self.cards.append(&card.button);
            widgets.push(card);
        }
        for (card, widget) in cards.iter().zip(widgets.iter()) {
            widget.show(card);
            if card.id == selected {
                widget.button.add_css_class("selected");
                self.graph
                    .select(Some((card.id.clone(), card.label.clone())));
            } else {
                widget.button.remove_css_class("selected");
            }
        }
    }

    fn shift(&self, delta: i32) {
        self.offset.set(self.offset.get() + delta);
        self.render();
    }

    fn render(&self) {
        // The time axis ends at now, so it moves on while the panel is shut.
        self.graph.refresh();
        self.date.set_text(&today_text());
        let month = Month::for_offset(self.offset.get());
        self.month_label.set_text(&month.label);
        while let Some(child) = self.grid_slot.first_child() {
            self.grid_slot.remove(&child);
        }
        self.grid_slot.append(&day_grid(&month));
    }
}

/// One feed card button. Its click handler reads the card it shows from
/// `card`, so the button outlives the snapshot that created it.
struct FeedCardWidgets {
    button: gtk::Button,
    name: gtk::Label,
    value: gtk::Label,
    /// The id and label of the card shown.
    card: Rc<RefCell<(String, String)>>,
}

impl FeedCardWidgets {
    fn new(view: &Rc<CalendarView>) -> Self {
        let button = gtk::Button::new();
        button.add_css_class("FeedCard");
        button.set_focus_on_click(false);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 1);

        let name = gtk::Label::new(None);
        name.add_css_class("FeedName");
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        name.set_max_width_chars(1);
        name.set_hexpand(true);
        body.append(&name);

        let value = gtk::Label::new(None);
        value.add_css_class("FeedValue");
        value.set_ellipsize(gtk::pango::EllipsizeMode::End);
        body.append(&value);
        button.set_child(Some(&body));

        let card = Rc::new(RefCell::new((String::new(), String::new())));
        {
            let weak = Rc::downgrade(view);
            let card = Rc::clone(&card);
            button.connect_clicked(move |button| {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                for widgets in view.card_widgets.borrow().iter() {
                    widgets.button.remove_css_class("selected");
                }
                button.add_css_class("selected");
                view.graph.select(Some(card.borrow().clone()));
            });
        }

        Self {
            button,
            name,
            value,
            card,
        }
    }

    fn show(&self, card: &FeedCard) {
        let tooltip = card
            .tooltip
            .clone()
            .unwrap_or_else(|| format!("{}: {}", card.label, card.value));
        self.button.set_tooltip_text(Some(&tooltip));
        self.name.set_text(&card.label);
        self.value.set_text(&card.value);
        *self.card.borrow_mut() = (card.id.clone(), card.label.clone());
    }
}

/// The selected card's history over the snapshot's window, ending at now. The
/// line takes the label colour of `.FeedGraphLine`, and the top and bottom of
/// the scale sit in a gutter on the right.
struct FeedGraph {
    root: gtk::Overlay,
    area: gtk::DrawingArea,
    max: gtk::Label,
    min: gtk::Label,
    empty: gtk::Label,
    data: Rc<RefCell<GraphData>>,
}

struct GraphData {
    history: HashMap<String, Vec<FeedPoint>>,
    /// Card id and label.
    selected: Option<(String, String)>,
    window: Duration,
    unit: String,
}

impl Default for GraphData {
    fn default() -> Self {
        Self {
            history: HashMap::new(),
            selected: None,
            window: nosh_core::panel_feed::DEFAULT_WINDOW,
            unit: String::new(),
        }
    }
}

impl GraphData {
    /// The selected card's points inside the window, as seconds into the
    /// window and values.
    fn points(&self, now: SystemTime) -> Vec<(f64, f64)> {
        let start = now
            .checked_sub(self.window)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let Some(points) = self
            .selected
            .as_ref()
            .and_then(|(id, _)| self.history.get(id))
        else {
            return Vec::new();
        };
        // A point a little after now (the script's clock may run ahead) sits
        // on the right edge; one further ahead would draw past the plot.
        let latest = self.window + FUTURE_TOLERANCE;
        points
            .iter()
            .filter_map(|point| {
                let offset = point.at.duration_since(start).ok()?;
                (offset <= latest).then(|| (offset.min(self.window).as_secs_f64(), point.value))
            })
            .collect()
    }
}

impl FeedGraph {
    fn new() -> Rc<Self> {
        let area = gtk::DrawingArea::new();
        area.add_css_class("FeedGraphLine");
        area.set_size_request(-1, GRAPH_MIN_HEIGHT);
        area.set_vexpand(true);

        let label = |class: &str, valign: gtk::Align| {
            let label = gtk::Label::new(None);
            label.add_css_class(class);
            label.set_halign(gtk::Align::End);
            label.set_valign(valign);
            label.set_can_target(false);
            label
        };
        let max = label("FeedGraphLabel", gtk::Align::Start);
        let min = label("FeedGraphLabel", gtk::Align::End);
        let empty = label("FeedEmpty", gtk::Align::Center);
        empty.set_halign(gtk::Align::Center);

        let root = gtk::Overlay::new();
        root.add_css_class("FeedGraph");
        root.set_vexpand(true);
        root.set_child(Some(&area));
        root.add_overlay(&max);
        root.add_overlay(&min);
        root.add_overlay(&empty);

        let data = Rc::new(RefCell::new(GraphData::default()));
        {
            let data = Rc::clone(&data);
            area.set_draw_func(move |area, cr, width, height| {
                let data = data.borrow();
                let points = data.points(SystemTime::now());
                draw_graph(
                    area,
                    cr,
                    f64::from(width),
                    f64::from(height),
                    &points,
                    data.window,
                );
            });
        }

        let graph = Rc::new(Self {
            root,
            area,
            max,
            min,
            empty,
            data,
        });
        graph.refresh();
        graph
    }

    fn widget(&self) -> &gtk::Overlay {
        &self.root
    }

    fn selected(&self) -> Option<(String, String)> {
        self.data.borrow().selected.clone()
    }

    fn select(&self, card: Option<(String, String)>) {
        if self.data.borrow().selected == card {
            return;
        }
        self.data.borrow_mut().selected = card;
        self.refresh();
    }

    /// Takes the window and unit of `snapshot`, and the history of the
    /// `shown` cards only: no other card can be selected.
    fn set_snapshot(&self, snapshot: &FeedSnapshot, shown: &[FeedCard]) {
        {
            let mut data = self.data.borrow_mut();
            data.history = shown
                .iter()
                .map(|card| (card.id.clone(), card.history.clone()))
                .collect();
            data.window = snapshot.window;
            data.unit = snapshot.unit.clone();
        }
        self.refresh();
    }

    /// Updates the labels and redraws.
    fn refresh(&self) {
        let data = self.data.borrow();
        let points = data.points(SystemTime::now());
        let drawable = points.len() >= 2;
        self.max.set_visible(drawable);
        self.min.set_visible(drawable);
        self.empty.set_visible(!drawable && data.selected.is_some());
        self.empty
            .set_text(&format!("No readings in the {}", window_text(data.window)));
        // The labels mark the plot's top and bottom, so they use the same
        // widened range as the line.
        if let Some((lo, hi)) = display_range(&points) {
            self.max.set_text(&format!("{hi:.1}{}", data.unit));
            self.min.set_text(&format!("{lo:.1}{}", data.unit));
        }
        self.root.set_tooltip_text(
            data.selected
                .as_ref()
                .map(|(_, label)| format!("{label}, {}", window_text(data.window)))
                .as_deref(),
        );
        self.area.queue_draw();
    }
}

/// `last hour`, `last 6 hours`, `last 2 days`, `last 30 minutes`.
fn window_text(window: Duration) -> String {
    const HOUR: u64 = 3600;
    const DAY: u64 = 24 * HOUR;
    let seconds = window.as_secs();
    let (count, unit) = if seconds.is_multiple_of(DAY) {
        (seconds / DAY, "day")
    } else if seconds.is_multiple_of(HOUR) {
        (seconds / HOUR, "hour")
    } else {
        ((seconds + 30) / 60, "minute")
    };
    if count == 1 {
        format!("last {unit}")
    } else {
        format!("last {count} {unit}s")
    }
}

/// The value range the graph spans: the data's, widened to at least
/// [`GRAPH_MIN_SPAN`] around its middle.
fn display_range(points: &[(f64, f64)]) -> Option<(f64, f64)> {
    let (lo, hi) = points
        .iter()
        .fold(None, |range: Option<(f64, f64)>, &(_, value)| {
            Some(range.map_or((value, value), |(lo, hi)| (lo.min(value), hi.max(value))))
        })?;
    if hi - lo < GRAPH_MIN_SPAN {
        let middle = (lo + hi) / 2.0;
        Some((middle - GRAPH_MIN_SPAN / 2.0, middle + GRAPH_MIN_SPAN / 2.0))
    } else {
        Some((lo, hi))
    }
}

fn draw_graph(
    area: &gtk::DrawingArea,
    cr: &gtk::cairo::Context,
    width: f64,
    height: f64,
    points: &[(f64, f64)],
    window: Duration,
) {
    if points.len() < 2 {
        return;
    }
    let Some((lo, hi)) = display_range(points) else {
        return;
    };

    let plot_width = (width - GRAPH_GUTTER).max(1.0);
    let plot_height = (height - 2.0 * GRAPH_PAD_Y).max(1.0);
    let window = window.as_secs_f64().max(1.0);
    let to_xy = |&(seconds, value): &(f64, f64)| {
        (
            seconds / window * plot_width,
            GRAPH_PAD_Y + (hi - value) / (hi - lo) * plot_height,
        )
    };
    let coords: Vec<(f64, f64)> = points.iter().map(to_xy).collect();
    let color = area.color();
    let (r, g, b) = (
        f64::from(color.red()),
        f64::from(color.green()),
        f64::from(color.blue()),
    );

    let trace = |cr: &gtk::cairo::Context| {
        cr.move_to(coords[0].0, coords[0].1);
        for &(x, y) in &coords[1..] {
            cr.line_to(x, y);
        }
    };

    // Area under the line, fading out towards the bottom.
    let (first_x, last_x) = (coords[0].0, coords[coords.len() - 1].0);
    trace(cr);
    cr.line_to(last_x, height);
    cr.line_to(first_x, height);
    cr.close_path();
    let fill = gtk::cairo::LinearGradient::new(0.0, 0.0, 0.0, height);
    fill.add_color_stop_rgba(0.0, r, g, b, 0.28);
    fill.add_color_stop_rgba(1.0, r, g, b, 0.0);
    let _ = cr.set_source(&fill);
    let _ = cr.fill();

    trace(cr);
    cr.set_source_rgb(r, g, b);
    cr.set_line_width(1.5);
    cr.set_line_join(gtk::cairo::LineJoin::Round);
    cr.set_line_cap(gtk::cairo::LineCap::Round);
    let _ = cr.stroke();

    let (x, y) = coords[coords.len() - 1];
    cr.arc(x, y, 2.25, 0.0, std::f64::consts::TAU);
    let _ = cr.fill();
}

fn weekday_header() -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 1);
    row.add_css_class("CalendarWeekdays");
    row.set_halign(gtk::Align::Center);
    row.set_homogeneous(true);
    // Monday first, matching the day grid.
    for day in ["M", "T", "W", "T", "F", "S", "S"] {
        let label = gtk::Label::new(Some(day));
        label.add_css_class("CalendarWeekday");
        label.set_size_request(DAY_CELL, -1);
        row.append(&label);
    }
    row
}

fn day_grid(month: &Month) -> gtk::Grid {
    let grid = gtk::Grid::new();
    grid.add_css_class("CalendarGrid");
    grid.set_halign(gtk::Align::Center);
    grid.set_column_homogeneous(true);
    grid.set_row_homogeneous(true);
    grid.set_column_spacing(1);
    grid.set_row_spacing(1);

    let mut position = 0;
    for _ in 0..month.leading {
        grid.attach(&day_cell("", None), position % 7, position / 7, 1, 1);
        position += 1;
    }
    for day in 1..=month.days {
        let today = (month.today == Some(day)).then_some("today");
        grid.attach(
            &day_cell(&day.to_string(), today),
            position % 7,
            position / 7,
            1,
            1,
        );
        position += 1;
    }
    while position % 7 != 0 {
        grid.attach(&day_cell("", None), position % 7, position / 7, 1, 1);
        position += 1;
    }

    grid
}

fn day_cell(text: &str, extra: Option<&str>) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.add_css_class("CalendarDay");
    label.set_size_request(DAY_CELL, DAY_CELL);
    label.set_halign(gtk::Align::Center);
    label.set_valign(gtk::Align::Center);
    if let Some(extra) = extra {
        label.add_css_class(extra);
    }
    label
}

fn nav_button(icon_name: &str, tooltip: &str) -> gtk::Button {
    let button = gtk::Button::new();
    button.add_css_class("CalendarNav");
    button.set_focus_on_click(false);
    button.set_tooltip_text(Some(tooltip));
    button.set_child(Some(&gtk::Image::from_icon_name(icon_name)));
    button
}

fn section_title(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.add_css_class("CenterPanelSectionTitle");
    label.set_xalign(0.0);
    label
}

fn today_text() -> String {
    glib::DateTime::now_local()
        .and_then(|now| now.format("%A, %B %e"))
        .map(|text| text.to_string())
        .unwrap_or_else(|_| "Today".to_string())
}

/// Holds the marquee at each end before it reverses, in seconds.
const MARQUEE_PAUSE: f64 = 0.8;
/// Marquee travel in logical pixels per second.
const MARQUEE_SPEED: f64 = 26.0;

/// A single-line label that scrolls back and forth when the text is wider
/// than the space it was given. The panel passes the full track title here,
/// so the text stays readable instead of being cut in the middle.
struct Marquee {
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
    fn new(text: &str) -> Rc<Self> {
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

    fn widget(&self) -> &gtk::ScrolledWindow {
        &self.viewport
    }

    fn set_text(self: &Rc<Self>, text: &str) {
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

/// The media tab: cover art with the track text and transport controls on
/// top, then the seek bar and the volume slider. The widget keeps the last
/// model so the one-second tick can advance the elapsed time without waiting
/// for a D-Bus event.
struct MediaView {
    root: gtk::Box,
    art: gtk::Overlay,
    art_icon: gtk::Image,
    art_image: gtk::Picture,
    /// Identifies the track the art belongs to. A Firefox-family browser can
    /// drop the art URL from its metadata while keeping the track, so the URL
    /// alone cannot tell the panel when to reload.
    art_key: RefCell<String>,
    /// The art URL of the current track, used by the retry loop.
    art_url: RefCell<String>,
    /// The player identity. It decides whether the browser art fallback runs.
    identity: RefCell<String>,
    /// The directory Firefox-family browsers write their artwork into. Only
    /// a Firefox-family player sets it, so another player's art directory
    /// never stands in for the browser's.
    art_dir: RefCell<Option<PathBuf>>,
    /// When the current track was first seen. Artwork older than this belongs
    /// to the previous track.
    track_started: Cell<Option<SystemTime>>,
    /// The first track may use whatever image the browser already has, since
    /// the shell can start long after the browser wrote it.
    allow_any_art: Cell<bool>,
    art_loaded: Cell<bool>,
    /// Whether a load for the current track is in flight.
    art_loading: Cell<bool>,
    /// Load attempts for the current track, every one counted against
    /// `ART_RETRIES`.
    art_retries: Cell<u8>,
    /// Bumped on every track change, so a load that finishes late for an
    /// earlier track is dropped.
    art_generation: Cell<u64>,
    marquee: Rc<Marquee>,
    artist: gtk::Label,
    previous: gtk::Button,
    play: gtk::Button,
    play_icon: gtk::Image,
    next: gtk::Button,
    seek: gtk::Scale,
    /// Whether the pointer holds the seek slider. Model updates leave a held
    /// knob alone, and the seek is sent once on release.
    seek_dragging: Rc<Cell<bool>>,
    /// Where the held seek knob is, sent on release.
    seek_pending: Cell<Option<f64>>,
    elapsed: gtk::Label,
    total: gtk::Label,
    volume: gtk::Scale,
    /// Whether the pointer holds the volume slider. Model updates leave a
    /// held knob alone, and follow external changes otherwise.
    volume_dragging: Rc<Cell<bool>>,
    volume_icon: gtk::Image,
    volume_value: gtk::Label,
    core: Rc<Core>,
    model: RefCell<MediaModel>,
    updated: Cell<Instant>,
}

impl MediaView {
    fn new(core: Rc<Core>) -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("MediaPage");

        let sheet = gtk::Box::new(gtk::Orientation::Vertical, 10);
        sheet.add_css_class("MediaSheet");
        sheet.set_halign(gtk::Align::Fill);
        sheet.set_valign(gtk::Align::Center);

        // The art keeps the source aspect ratio, so the overlay is sized from
        // the image and centered in the sheet.
        let art = gtk::Overlay::new();
        art.add_css_class("MediaArt");
        art.set_halign(gtk::Align::Center);
        art.set_size_request(ART_SQUARE, ART_SQUARE);

        let art_image = gtk::Picture::new();
        art_image.add_css_class("MediaArtImage");
        art_image.set_content_fit(gtk::ContentFit::Cover);
        art_image.set_can_shrink(true);
        art_image.set_visible(false);
        let art_icon = gtk::Image::from_icon_name("audio-x-generic-symbolic");
        art_icon.add_css_class("MediaArtIcon");
        art_icon.set_halign(gtk::Align::Center);
        art_icon.set_valign(gtk::Align::Center);
        art_icon.set_can_target(false);

        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        controls.add_css_class("MediaControls");
        controls.set_halign(gtk::Align::Center);
        let previous = media_control("media-skip-backward-symbolic");
        let play_icon = gtk::Image::from_icon_name("media-playback-start-symbolic");
        let play = gtk::Button::new();
        play.add_css_class("MediaControl");
        play.add_css_class("MediaPlay");
        play.set_focus_on_click(false);
        play.set_child(Some(&play_icon));
        let next = media_control("media-skip-forward-symbolic");
        controls.append(&previous);
        controls.append(&play);
        controls.append(&next);

        let marquee = Marquee::new("Nothing playing");
        let artist = gtk::Label::new(Some("Start a player to see it here"));
        artist.add_css_class("MediaArtist");
        artist.set_xalign(0.5);
        artist.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        artist.set_single_line_mode(true);
        // Overlay children count toward the overlay width. This cap keeps a
        // long artist name from widening the art beyond its aspect ratio.
        artist.set_max_width_chars(18);

        let scrim = gtk::Box::new(gtk::Orientation::Vertical, 2);
        scrim.add_css_class("MediaArtScrim");
        scrim.set_halign(gtk::Align::Fill);
        scrim.set_valign(gtk::Align::End);
        scrim.append(marquee.widget());
        scrim.append(&artist);
        scrim.append(&controls);

        art.set_child(Some(&art_image));
        art.add_overlay(&art_icon);
        art.add_overlay(&scrim);
        sheet.append(&art);

        let seek = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        seek.add_css_class("MediaSeek");
        let elapsed = media_time("0:00");
        seek.append(&elapsed);
        let progress = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.001);
        progress.add_css_class("MediaSlider");
        progress.set_draw_value(false);
        progress.set_hexpand(true);
        progress.set_sensitive(false);
        seek.append(&progress);
        let total = media_time("--:--");
        seek.append(&total);
        sheet.append(&seek);

        let volume = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        volume.add_css_class("MediaVolume");
        let volume_icon = gtk::Image::from_icon_name("audio-volume-high-symbolic");
        volume_icon.add_css_class("MediaVolumeIcon");
        volume.append(&volume_icon);
        let level = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 100.0, 1.0);
        level.add_css_class("MediaSlider");
        level.set_draw_value(false);
        level.set_hexpand(true);
        level.set_sensitive(false);
        volume.append(&level);
        let value = gtk::Label::new(Some("--"));
        value.add_css_class("MediaVolumeValue");
        value.set_width_chars(3);
        volume.append(&value);
        sheet.append(&volume);

        root.append(&sheet);

        let view = Rc::new(Self {
            root,
            art,
            art_icon,
            art_image,
            art_key: RefCell::new(String::new()),
            art_url: RefCell::new(String::new()),
            identity: RefCell::new(String::new()),
            art_dir: RefCell::new(None),
            track_started: Cell::new(None),
            allow_any_art: Cell::new(true),
            art_loaded: Cell::new(false),
            art_loading: Cell::new(false),
            art_retries: Cell::new(0),
            art_generation: Cell::new(0),
            marquee,
            artist,
            previous,
            play,
            play_icon,
            next,
            seek: progress,
            seek_dragging: Rc::new(Cell::new(false)),
            seek_pending: Cell::new(None),
            elapsed,
            total,
            volume: level,
            volume_dragging: Rc::new(Cell::new(false)),
            volume_icon,
            volume_value: value,
            core,
            model: RefCell::new(MediaModel::default()),
            updated: Cell::new(Instant::now()),
        });

        {
            let core = Rc::clone(&view.core);
            view.previous
                .connect_clicked(move |_| core.send(MediaCommand::Previous));
        }
        {
            let core = Rc::clone(&view.core);
            view.play
                .connect_clicked(move |_| core.send(MediaCommand::PlayPause));
        }
        {
            let core = Rc::clone(&view.core);
            view.next
                .connect_clicked(move |_| core.send(MediaCommand::Next));
        }
        {
            let weak = Rc::downgrade(&view);
            view.seek.connect_change_value(move |_, _, value| {
                if let Some(view) = weak.upgrade() {
                    let value = value.clamp(0.0, 1.0);
                    if view.seek_dragging.get() {
                        // A drag sends one seek on release. Until then only
                        // the time label follows the knob.
                        view.seek_pending.set(Some(value));
                        let length = view.model.borrow().length;
                        if let Some(length) = length {
                            view.elapsed
                                .set_text(&format_duration(length.mul_f64(value)));
                        }
                    } else {
                        view.send_seek(value);
                    }
                }
                glib::Propagation::Proceed
            });
        }
        {
            let weak = Rc::downgrade(&view);
            track_drag(&view.seek, &view.seek_dragging, move || {
                if let Some(view) = weak.upgrade() {
                    if let Some(value) = view.seek_pending.take() {
                        view.send_seek(value);
                    }
                }
            });
        }
        {
            let weak = Rc::downgrade(&view);
            view.volume.connect_change_value(move |_, _, value| {
                if let Some(view) = weak.upgrade() {
                    // The core keeps only the last of queued volume changes,
                    // so a drag can follow the knob live.
                    view.core
                        .send(MediaCommand::SetVolume(value.clamp(0.0, 100.0) / 100.0));
                }
                glib::Propagation::Proceed
            });
        }
        track_drag(&view.volume, &view.volume_dragging, || {});
        view
    }

    fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// Seeks to `progress` of the track. The shown position moves at once, so
    /// the knob does not jump back before the player reports the new one.
    fn send_seek(&self, progress: f64) {
        let Some(length) = self.model.borrow().length else {
            return;
        };
        let target = length.mul_f64(progress.clamp(0.0, 1.0));
        self.model.borrow_mut().position = target;
        self.updated.set(Instant::now());
        self.elapsed.set_text(&format_duration(target));
        self.core.send(MediaCommand::Seek(
            target.as_millis().min(u64::MAX as u128) as u64
        ));
    }

    /// Tells the core whether the media view is on screen. The service polls
    /// the playback position only when it is. The bar's title arrives over the
    /// watch.
    fn set_visible(&self, visible: bool) {
        if visible {
            // Art written while the tab was hidden gets another round.
            self.art_retries.set(0);
        }
        self.core.send(MediaCommand::SetVisible(visible));
    }

    /// Shows the player the core picked.
    fn render(self: &Rc<Self>, model: &MediaModel) {
        let active = model.is_active();
        let (title, subtitle) = if active {
            (model.title.clone(), model.subtitle())
        } else {
            (
                "Nothing playing".to_string(),
                "Start a player to see it here".to_string(),
            )
        };
        self.marquee.set_text(&title);
        self.artist.set_text(&subtitle);

        let playing = model.status.is_playing();
        self.play_icon.set_icon_name(Some(if playing {
            "media-playback-pause-symbolic"
        } else {
            "media-playback-start-symbolic"
        }));
        self.previous.set_sensitive(active && model.can_previous);
        self.next.set_sensitive(active && model.can_next);
        self.play
            .set_sensitive(active && (model.can_play || model.can_pause));
        self.seek
            .set_sensitive(active && model.can_seek && model.length.is_some());
        self.volume.set_sensitive(active);

        self.total.set_text(
            &model
                .length
                .map(format_duration)
                .unwrap_or_else(|| "--:--".to_string()),
        );
        if !self.seek_dragging.get() {
            self.elapsed.set_text(&format_duration(model.position));
            self.seek.set_value(model.progress());
        }

        let volume = (model.volume * 100.0).round().clamp(0.0, 100.0);
        if !self.volume_dragging.get() {
            self.volume.set_value(volume);
        }
        self.volume_value.set_text(&format!("{}%", volume as i32));
        self.volume_icon
            .set_icon_name(Some(volume_icon_name(volume / 100.0)));

        // The art loads when the track changes. The panel tick retries a
        // failed load, within the cap; a model update for the same track
        // does not, since it arrives every poll.
        let key = art_key(model);
        if *self.art_key.borrow() != key {
            let first = self.art_key.borrow().is_empty();
            *self.art_key.borrow_mut() = key;
            *self.art_url.borrow_mut() = model.art_url.clone();
            *self.identity.borrow_mut() = model.identity.clone();
            self.allow_any_art.set(first);
            self.track_started.set(Some(SystemTime::now()));
            self.art_loaded.set(false);
            self.art_loading.set(false);
            self.art_retries.set(0);
            self.art_generation
                .set(self.art_generation.get().wrapping_add(1));
            self.refresh_art();
        }

        *self.model.borrow_mut() = model.clone();
        self.updated.set(Instant::now());
    }

    /// Loads the cover art for the current track. A player may publish the URL
    /// before the file it points at is complete, so the panel tick keeps
    /// retrying instead of leaving the placeholder for the rest of the track.
    /// Firefox-family browsers sometimes omit the URL entirely while still
    /// writing the image, so that case falls back to the newest file in their
    /// artwork directory.
    ///
    /// Every attempt counts against `ART_RETRIES`. Files are read and decoded
    /// at the shown size on a worker thread, and remote URLs are fetched
    /// asynchronously, so the UI thread never waits on a load.
    fn refresh_art(self: &Rc<Self>) {
        if self.art_loaded.get() || self.art_loading.get() {
            return;
        }
        let attempts = self.art_retries.get();
        if attempts >= ART_RETRIES {
            return;
        }
        self.art_retries.set(attempts + 1);
        self.art_loading.set(true);

        let url = self.art_url.borrow().clone();
        let generation = self.art_generation.get();
        let weak = Rc::downgrade(self);

        if is_remote_url(&url) {
            glib::spawn_future_local(async move {
                let art = match gtk::gio::File::for_uri(&url).load_contents_future().await {
                    Ok((bytes, _)) => {
                        let bytes = bytes.to_vec();
                        gtk::gio::spawn_blocking(move || decode_art(&bytes))
                            .await
                            .ok()
                            .flatten()
                    }
                    Err(error) => {
                        tracing::debug!(%url, %error, "remote cover art could not be fetched");
                        None
                    }
                };
                if let Some(view) = weak.upgrade() {
                    // A failed fetch is not retried: the network or a missing
                    // URI handler will not change within a few seconds.
                    view.finish_art(generation, art, None, true);
                }
            });
            return;
        }

        let path = art_path(&url);
        let firefox = self.identity_is_firefox_family();
        if firefox {
            if let Some(parent) = path.as_deref().and_then(Path::parent) {
                *self.art_dir.borrow_mut() = Some(parent.to_path_buf());
            }
        }
        let browser = firefox.then(|| BrowserArt {
            dir: self.art_dir.borrow().clone(),
            since: if self.allow_any_art.get() {
                None
            } else {
                self.track_started.get()
            },
        });

        glib::spawn_future_local(async move {
            let loaded = gtk::gio::spawn_blocking(move || load_local_art(path, browser))
                .await
                .unwrap_or((None, None));
            if let Some(view) = weak.upgrade() {
                view.finish_art(generation, loaded.0, loaded.1, false);
            }
        });
    }

    /// Shows a finished load, unless the track changed meanwhile.
    fn finish_art(
        &self,
        generation: u64,
        art: Option<LoadedArt>,
        dir: Option<PathBuf>,
        remote: bool,
    ) {
        if generation != self.art_generation.get() {
            return;
        }
        self.art_loading.set(false);
        if let Some(dir) = dir {
            *self.art_dir.borrow_mut() = Some(dir);
        }
        let Some(art) = art else {
            if remote {
                self.art_retries.set(ART_RETRIES);
            }
            if self.art_retries.get() >= ART_RETRIES {
                tracing::debug!(
                    url = %self.art_url.borrow(),
                    "cover art could not be loaded"
                );
            }
            self.show_placeholder();
            return;
        };

        self.art.set_size_request(art.width, art.height);
        self.art_image.set_paintable(Some(&art.texture));
        self.art_image.set_visible(true);
        self.art_icon.set_visible(false);
        self.art_loaded.set(true);
    }

    fn identity_is_firefox_family(&self) -> bool {
        let identity = self.identity.borrow().to_ascii_lowercase();
        identity.contains("firefox") || identity.contains("zen") || identity.contains("mozilla")
    }

    fn show_placeholder(&self) {
        self.art.set_size_request(ART_SQUARE, ART_SQUARE);
        self.art_image.set_paintable(None::<&gdk::Texture>);
        self.art_image.set_visible(false);
        self.art_icon.set_visible(true);
    }

    /// Advances the elapsed label and slider between backend events. The
    /// backend model carries the position at the moment of its last read, so
    /// the time since then is added without changing the stored base.
    fn advance(self: &Rc<Self>) {
        let (active, playing, length, position) = {
            let model = self.model.borrow();
            (
                model.is_active(),
                model.status.is_playing(),
                model.length,
                model.position,
            )
        };
        if !active {
            return;
        }

        self.refresh_art();

        if !playing {
            return;
        }
        let Some(length) = length else {
            return;
        };
        if length.is_zero() {
            return;
        }

        if self.seek_dragging.get() {
            return;
        }
        let position = (position + self.updated.get().elapsed()).min(length);
        self.elapsed.set_text(&format_duration(position));
        self.seek
            .set_value(position.as_secs_f64() / length.as_secs_f64());
    }
}

/// Keeps `dragging` true while the pointer holds `scale`, and runs `released`
/// when it lets go. The controller watches in the capture phase and never
/// claims the events, so the slider's own drag handling is unchanged. An
/// unmapped slider cannot be held, which also covers a release that never
/// arrives because the panel closed mid-drag.
fn track_drag(scale: &gtk::Scale, dragging: &Rc<Cell<bool>>, released: impl Fn() + 'static) {
    let released = Rc::new(released);
    let controller = gtk::EventControllerLegacy::new();
    controller.set_propagation_phase(gtk::PropagationPhase::Capture);
    {
        let dragging = Rc::clone(dragging);
        let released = Rc::clone(&released);
        controller.connect_event(move |_, event| {
            match event.event_type() {
                gdk::EventType::ButtonPress | gdk::EventType::TouchBegin => dragging.set(true),
                gdk::EventType::ButtonRelease
                | gdk::EventType::TouchEnd
                | gdk::EventType::TouchCancel
                    if dragging.replace(false) =>
                {
                    released();
                }
                _ => {}
            }
            glib::Propagation::Proceed
        });
    }
    scale.add_controller(controller);

    let dragging = Rc::clone(dragging);
    scale.connect_unmap(move |_| {
        if dragging.replace(false) {
            released();
        }
    });
}

/// Identifies the track, so a metadata update that drops the art URL still
/// reloads when the track changes.
fn art_key(model: &MediaModel) -> String {
    format!(
        "{}\u{1f}{}\u{1f}{}\u{1f}{}",
        model.player.as_deref().unwrap_or_default(),
        model.title,
        model.artist,
        model.art_url
    )
}

fn art_path(url: &str) -> Option<PathBuf> {
    gtk::gio::File::for_uri(url).path()
}

fn is_remote_url(url: &str) -> bool {
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://")
}

/// Decoded cover art, scaled to the size the panel shows it at.
struct LoadedArt {
    texture: gdk::Texture,
    width: i32,
    height: i32,
}

/// Where a Firefox-family browser's art may be, for a track without a usable
/// art URL.
struct BrowserArt {
    /// The artwork directory, when already known.
    dir: Option<PathBuf>,
    /// Images older than this belong to an earlier track. `None` accepts any.
    since: Option<SystemTime>,
}

/// Loads the art from a local file, then from the browser's artwork
/// directory. Runs on a worker thread. Also returns the browser directory it
/// found, so the next load does not search for it again.
fn load_local_art(
    path: Option<PathBuf>,
    browser: Option<BrowserArt>,
) -> (Option<LoadedArt>, Option<PathBuf>) {
    if let Some(art) = path.and_then(|path| std::fs::read(path).ok()) {
        if let Some(art) = decode_art(&art) {
            return (Some(art), None);
        }
    }
    let Some(browser) = browser else {
        return (None, None);
    };
    let Some(dir) = browser.dir.or_else(find_browser_art_dir) else {
        return (None, None);
    };
    let art = newest_image(&dir)
        .filter(|(modified, _)| {
            browser
                .since
                .is_none_or(|started| *modified + ART_STALE_TOLERANCE >= started)
        })
        .and_then(|(_, file)| std::fs::read(file).ok())
        .and_then(|bytes| decode_art(&bytes));
    (art, Some(dir))
}

/// Decodes an image straight to the size the art box shows it at, so a large
/// cover is never held at full size.
fn decode_art(bytes: &[u8]) -> Option<LoadedArt> {
    use gtk::gdk_pixbuf::prelude::*;

    let loader = gtk::gdk_pixbuf::PixbufLoader::new();
    loader.connect_size_prepared(|loader, width, height| {
        let (width, height) = art_size(width, height);
        loader.set_size(width, height);
    });
    let written = loader.write(bytes);
    // A loader must be closed even after a failed write.
    let closed = loader.close();
    written.ok()?;
    closed.ok()?;
    let pixbuf = loader.pixbuf()?;
    Some(LoadedArt {
        texture: gdk::Texture::for_pixbuf(&pixbuf),
        width: pixbuf.width(),
        height: pixbuf.height(),
    })
}

/// The browser art directory for the Firefox family. Each browser keeps its
/// profile root in a different place, but all of them write artwork into a
/// `firefox-mpris` directory under it.
fn find_browser_art_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let home = Path::new(&home);
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    let roots = [
        home.join(".zen"),
        home.join(".mozilla/firefox"),
        config.join("mozilla/firefox"),
        home.join(".librewolf"),
        home.join(".waterfox"),
        home.join(".floorp"),
    ];

    let mut best: Option<(SystemTime, PathBuf)> = None;
    for root in roots {
        let dir = root.join("firefox-mpris");
        let Some((modified, _)) = newest_image(&dir) else {
            continue;
        };
        if best.as_ref().is_none_or(|(time, _)| modified > *time) {
            best = Some((modified, dir));
        }
    }
    best.map(|(_, dir)| dir)
}

fn newest_image(dir: &Path) -> Option<(SystemTime, PathBuf)> {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        let is_image = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                matches!(
                    extension.to_ascii_lowercase().as_str(),
                    "png" | "jpg" | "jpeg" | "webp"
                )
            });
        if !is_image || !path.is_file() {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified()) else {
            continue;
        };
        if best.as_ref().is_none_or(|(time, _)| modified > *time) {
            best = Some((modified, path));
        }
    }
    best
}

/// Fits the cover inside the art box without changing its aspect ratio.
fn art_size(width: i32, height: i32) -> (i32, i32) {
    if width <= 0 || height <= 0 {
        return (ART_SQUARE, ART_SQUARE);
    }
    let aspect = f64::from(width) / f64::from(height);
    let max_width = f64::from(ART_MAX_WIDTH);
    let max_height = f64::from(ART_MAX_HEIGHT);
    let (mut width, mut height) = if aspect >= max_width / max_height {
        (max_width, max_width / aspect)
    } else {
        (max_height * aspect, max_height)
    };
    if height < f64::from(ART_MIN_HEIGHT) {
        height = f64::from(ART_MIN_HEIGHT);
        width = (height * aspect).min(max_width);
    }
    (
        (width.round() as i32).max(1),
        (height.round() as i32).max(1),
    )
}

fn media_control(icon_name: &str) -> gtk::Button {
    let button = gtk::Button::new();
    button.add_css_class("MediaControl");
    button.set_focus_on_click(false);
    button.set_child(Some(&gtk::Image::from_icon_name(icon_name)));
    button
}

fn media_time(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.add_css_class("MediaTime");
    label
}

fn format_duration(duration: Duration) -> String {
    let total = duration.as_secs();
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

fn volume_icon_name(volume: f64) -> &'static str {
    if volume <= 0.0 {
        "audio-volume-muted-symbolic"
    } else if volume < 0.33 {
        "audio-volume-low-symbolic"
    } else if volume < 0.66 {
        "audio-volume-medium-symbolic"
    } else {
        "audio-volume-high-symbolic"
    }
}

struct Month {
    label: String,
    leading: i32,
    days: i32,
    today: Option<i32>,
}

impl Month {
    /// The month `offset` months from now. Without a usable clock the grid is
    /// empty rather than showing a made-up month.
    fn for_offset(offset: i32) -> Self {
        let now = glib::DateTime::now_local().or_else(|_| glib::DateTime::now_utc());
        now.ok()
            .and_then(|now| Self::from_date(&now, offset))
            .unwrap_or_else(Self::empty)
    }

    fn from_date(now: &glib::DateTime, offset: i32) -> Option<Self> {
        let today = now.day_of_month();
        let first = now.add_days(1 - today).ok()?;
        let month = first.add_months(offset).ok()?;

        let leading = month.day_of_week() - 1;
        let days = month
            .add_months(1)
            .ok()
            .and_then(|date| date.add_days(-1).ok())
            .map(|date| date.day_of_month())
            .unwrap_or(30);
        let label = month
            .format("%B %Y")
            .map(|text| text.to_string())
            .unwrap_or_else(|_| "This month".to_string());

        Some(Self {
            label,
            leading,
            days,
            today: (offset == 0).then_some(today),
        })
    }

    fn empty() -> Self {
        Self {
            label: String::new(),
            leading: 0,
            days: 0,
            today: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_points_stay_inside_the_window() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        let at = |offset: i64| FeedPoint {
            at: SystemTime::UNIX_EPOCH
                + Duration::from_secs(10_000_u64.saturating_add_signed(offset)),
            value: offset as f64,
        };
        let data = GraphData {
            history: HashMap::from([(
                "a".to_string(),
                vec![at(-4000), at(-1800), at(0), at(30), at(600)],
            )]),
            selected: Some(("a".to_string(), "A".to_string())),
            window: Duration::from_secs(3600),
            unit: String::new(),
        };
        // Before the window: dropped. Slightly ahead: on the right edge.
        // Far ahead: dropped.
        assert_eq!(
            data.points(now),
            vec![(1800.0, -1800.0), (3600.0, 0.0), (3600.0, 30.0)]
        );
    }

    #[test]
    fn only_web_art_urls_are_fetched() {
        assert!(is_remote_url("https://i.scdn.co/image/ab67"));
        assert!(is_remote_url("HTTP://example.org/a.png"));
        assert!(!is_remote_url("file:///tmp/art.png"));
        assert!(!is_remote_url(""));
        assert!(!is_remote_url("http"));
    }

    #[test]
    fn undecodable_art_is_rejected() {
        assert!(decode_art(b"not an image").is_none());
        assert!(decode_art(b"").is_none());
    }

    #[test]
    fn a_month_is_laid_out_from_its_first_day() {
        let now = glib::DateTime::from_local(2026, 10, 24, 12, 0, 0.0).unwrap();
        let month = Month::from_date(&now, 0).unwrap();
        assert_eq!((month.leading, month.days, month.today), (3, 31, Some(24)));

        let month = Month::from_date(&now, 1).unwrap();
        assert_eq!((month.leading, month.days, month.today), (6, 30, None));
    }
}
