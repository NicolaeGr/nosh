//! A centre panel section fed by a user script.
//!
//! nosh knows nothing about the data. The script prints JSON snapshots of
//! cards, optionally with a history graph per card, and nosh renders them.
//! See `docs/panel-feed.md` for the protocol.

pub mod model;
pub mod service;

pub use model::PanelFeedCommand;
pub use model::PanelFeedEvent;
pub use model::{
    load_panel_feed_config, parse_panel_feed_config, parse_snapshot, resolve_program, FeedCard,
    FeedPoint, FeedSnapshot, PanelFeedConfig, DEFAULT_WINDOW, MAX_CARDS, MAX_POINTS,
};
pub use service::PanelFeedService;
