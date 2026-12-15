//! The panel feed cards and the graph of the selected one.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use gtk::prelude::*;
use gtk4 as gtk;
use nosh_core::{FeedCard, FeedPoint, FeedSnapshot};

use super::calendar::CalendarView;

/// How far past now a feed point may be stamped and still be drawn.
const FUTURE_TOLERANCE: Duration = Duration::from_secs(60);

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

/// One feed card button. Its click handler reads the card it shows from
/// `card`, so the button outlives the snapshot that created it.
pub(super) struct FeedCardWidgets {
    pub(super) button: gtk::Button,
    name: gtk::Label,
    value: gtk::Label,
    /// The id and label of the card shown.
    card: Rc<RefCell<(String, String)>>,
}

impl FeedCardWidgets {
    pub(super) fn new(view: &Rc<CalendarView>) -> Self {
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

    pub(super) fn show(&self, card: &FeedCard) {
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
pub(super) struct FeedGraph {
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
    pub(super) fn new() -> Rc<Self> {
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

    pub(super) fn widget(&self) -> &gtk::Overlay {
        &self.root
    }

    pub(super) fn selected(&self) -> Option<(String, String)> {
        self.data.borrow().selected.clone()
    }

    pub(super) fn select(&self, card: Option<(String, String)>) {
        if self.data.borrow().selected == card {
            return;
        }
        self.data.borrow_mut().selected = card;
        self.refresh();
    }

    /// Takes the window and unit of `snapshot`, and the history of the
    /// `shown` cards only: no other card can be selected.
    pub(super) fn set_snapshot(&self, snapshot: &FeedSnapshot, shown: &[FeedCard]) {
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
    pub(super) fn refresh(&self) {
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
}
