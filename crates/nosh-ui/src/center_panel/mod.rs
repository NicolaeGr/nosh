//! The centre island panel: its window, header, and animation. The submodules
//! hold the notifications, the calendar with the panel feed, and the media tab.
//!
//! The panel is a transparent overlay window with a single card. The card
//! starts at the measured centre island, grows to the panel size with an
//! overshoot, and shrinks back before the window is hidden. The clock label
//! stays pinned to the card's left edge and the media label to its right edge,
//! so they travel to opposite corners while the card grows.

mod art;
mod calendar;
mod feed;
mod marquee;
mod media;
mod notifications;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Instant;

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use nosh_core::{Core, FeedSnapshot, MediaModel, PanelFeedCommand};

use crate::notifications::NotificationHistory;
use calendar::CalendarView;
use media::MediaView;
use notifications::NotificationsView;

/// Panel size in logical pixels. The stylesheet uses a 12px root font. The
/// calendar tab is wider than the media tab.
const CALENDAR_WIDTH: i32 = 48 * 12;
const MEDIA_WIDTH: i32 = 32 * 12;
const PANEL_HEIGHT: i32 = 29 * 12;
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

/// The calendar column keeps one third of the panel content width. The panel
/// padding and divider take the rest.
const CALENDAR_COLUMN_WIDTH: i32 = 176;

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

    /// Rebuilds the notification list after it changed. A hidden panel waits,
    /// because `open` rebuilds it anyway.
    pub fn refresh_notifications(&self) {
        if self.is_open() {
            self.inner.notifications_view.queue_refresh();
        }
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
    let media_view = MediaView::new(Rc::clone(&core));
    let notifications_view = NotificationsView::new(core, history);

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

fn section_title(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.add_css_class("CenterPanelSectionTitle");
    label.set_xalign(0.0);
    label
}
