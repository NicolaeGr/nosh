//! The calendar column of the centre panel: the month grid and the panel
//! feed cards.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use nosh_core::FeedSnapshot;

use super::feed::{FeedCardWidgets, FeedGraph};
use super::section_title;

/// Side of a calendar day cell, matching 1.75em at the 12px root font.
const DAY_CELL: i32 = 21;

/// Cards that fit in the calendar column.
const FEED_CARDS: usize = 3;

/// The calendar side: a working month switcher, the day grid, and the panel
/// feed's cards with a graph of the selected card's history.
pub(super) struct CalendarView {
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
    pub(super) card_widgets: RefCell<Vec<FeedCardWidgets>>,
    /// Shown in the card row when the feed has no cards.
    cards_empty: gtk::Label,
    pub(super) graph: Rc<FeedGraph>,
    offset: Cell<i32>,
}

impl CalendarView {
    pub(super) fn new(date: gtk::Label) -> Rc<Self> {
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

    pub(super) fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// `None` means the script is not running. The selected card stays
    /// selected while it is listed, and the first card is selected otherwise.
    pub(super) fn set_feed(self: &Rc<Self>, snapshot: Option<&FeedSnapshot>) {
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

    pub(super) fn render(&self) {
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

fn today_text() -> String {
    glib::DateTime::now_local()
        .and_then(|now| now.format("%A, %B %e"))
        .map(|text| text.to_string())
        .unwrap_or_else(|_| "Today".to_string())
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
    fn a_month_is_laid_out_from_its_first_day() {
        let now = glib::DateTime::from_local(2026, 10, 24, 12, 0, 0.0).unwrap();
        let month = Month::from_date(&now, 0).unwrap();
        assert_eq!((month.leading, month.days, month.today), (3, 31, Some(24)));

        let month = Month::from_date(&now, 1).unwrap();
        assert_eq!((month.leading, month.days, month.today), (6, 30, None));
    }
}
