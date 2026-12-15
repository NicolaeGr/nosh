//! The now-playing model shared by the bar, the panel, and the backend.

use std::collections::HashMap;
use std::time::Duration;

/// The MPRIS playback state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PlaybackStatus {
    Playing,
    Paused,
    #[default]
    Stopped,
}

impl PlaybackStatus {
    pub fn parse(value: &str) -> Self {
        match value {
            "Playing" => Self::Playing,
            "Paused" => Self::Paused,
            _ => Self::Stopped,
        }
    }

    pub const fn is_playing(self) -> bool {
        matches!(self, Self::Playing)
    }
}

/// The track and controls of one MPRIS player.
///
/// An empty model means no player is running. `player` holds the bus name, so
/// a transport command reaches the player the model was read from.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaModel {
    pub player: Option<String>,
    pub identity: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub art_url: String,
    pub track_id: String,
    pub status: PlaybackStatus,
    pub position: Duration,
    pub length: Option<Duration>,
    pub can_previous: bool,
    pub can_next: bool,
    pub can_play: bool,
    pub can_pause: bool,
    pub can_seek: bool,
    pub volume: f64,
}

impl MediaModel {
    /// Whether there is a player with a track to show.
    pub fn is_active(&self) -> bool {
        self.player.is_some() && !self.title.is_empty()
    }

    /// The line under the title. An empty artist falls back to the album, then
    /// to a neutral label.
    pub fn subtitle(&self) -> String {
        if !self.artist.is_empty() {
            self.artist.clone()
        } else if !self.album.is_empty() {
            self.album.clone()
        } else if !self.identity.is_empty() {
            self.identity.clone()
        } else {
            "Unknown artist".to_string()
        }
    }

    /// How much of the track has played, from 0 to 1.
    pub fn progress(&self) -> f64 {
        let Some(length) = self.length else {
            return 0.0;
        };
        if length.is_zero() {
            return 0.0;
        }
        (self.position.as_secs_f64() / length.as_secs_f64()).clamp(0.0, 1.0)
    }
}

/// Picks the player the shell shows, remembering earlier picks.
///
/// The shown player stays until another one plays while it does not, so
/// pausing a track keeps it on screen. When the shown player has to change,
/// a playing player wins over a paused one, and among those the one whose
/// track or state changed last. The first bus name breaks ties.
#[derive(Debug, Default)]
pub struct PlayerPicker {
    current: Option<String>,
    /// The track and state each player had at the last pick, and the pick
    /// count at which they last changed.
    seen: HashMap<String, (PlaybackStatus, String, u64)>,
    picks: u64,
}

impl PlayerPicker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the player to show, or an empty model when no player runs.
    pub fn pick(&mut self, mut players: Vec<MediaModel>) -> MediaModel {
        self.picks += 1;
        players.sort_by(|a, b| a.player.cmp(&b.player));

        let mut seen = HashMap::with_capacity(players.len());
        for model in &players {
            let Some(name) = model.player.clone() else {
                continue;
            };
            let changed = match self.seen.get(&name) {
                Some((status, title, changed))
                    if *status == model.status && *title == model.title =>
                {
                    *changed
                }
                _ => self.picks,
            };
            seen.insert(name, (model.status, model.title.clone(), changed));
        }
        self.seen = seen;

        let current = self.current.as_deref().and_then(|current| {
            players
                .iter()
                .position(|model| model.player.as_deref() == Some(current))
        });
        let someone_else_plays = players
            .iter()
            .enumerate()
            .any(|(index, model)| Some(index) != current && model.status.is_playing());
        let index = match current {
            Some(index) if players[index].status.is_playing() || !someone_else_plays => Some(index),
            _ => self
                .latest(&players, |status| status.is_playing())
                .or_else(|| self.latest(&players, |status| status == PlaybackStatus::Paused))
                .or(current)
                .or((!players.is_empty()).then_some(0)),
        };

        let picked = index
            .and_then(|index| players.into_iter().nth(index))
            .unwrap_or_default();
        self.current = picked.player.clone();
        picked
    }

    /// The player in `status` whose track or state changed last.
    fn latest(
        &self,
        players: &[MediaModel],
        status: impl Fn(PlaybackStatus) -> bool,
    ) -> Option<usize> {
        let mut best: Option<(usize, u64)> = None;
        for (index, model) in players.iter().enumerate() {
            if !status(model.status) {
                continue;
            }
            let changed = model
                .player
                .as_ref()
                .and_then(|name| self.seen.get(name))
                .map_or(0, |(_, _, changed)| *changed);
            if best.is_none_or(|(_, best)| changed > best) {
                best = Some((index, changed));
            }
        }
        best.map(|(index, _)| index)
    }
}

/// A command for the media service.
#[derive(Debug, Clone, PartialEq)]
pub enum MediaCommand {
    PlayPause,
    Next,
    Previous,
    /// Seek the current track to an absolute position in milliseconds.
    Seek(u64),
    SetVolume(f64),
    /// Whether the media view is on screen. The service polls the playback
    /// position only while it is. When hidden, the D-Bus watch still reports
    /// metadata changes and the bar keeps the title current.
    SetVisible(bool),
}

/// The now-playing player.
#[derive(Debug, Clone, PartialEq)]
pub enum MediaEvent {
    /// Fresh state after startup or a backend reconnect.
    Snapshot(MediaModel),
    /// The track, playback state, position, or controls changed.
    Changed(MediaModel),
    /// A transport command failed.
    WriteFailed(String),
    /// The session bus is missing or left.
    Unavailable,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track() -> MediaModel {
        MediaModel {
            player: Some("org.mpris.MediaPlayer2.spotify".to_string()),
            identity: "Spotify".to_string(),
            title: "Midnight City".to_string(),
            artist: "M83".to_string(),
            length: Some(Duration::from_secs(238)),
            position: Duration::from_secs(84),
            status: PlaybackStatus::Playing,
            ..MediaModel::default()
        }
    }

    #[test]
    fn a_titled_player_is_active() {
        assert!(track().is_active());
    }

    #[test]
    fn a_missing_player_or_title_is_inactive() {
        let mut model = track();
        model.player = None;
        assert!(!model.is_active());

        let mut model = track();
        model.title.clear();
        assert!(!model.is_active());
    }

    #[test]
    fn the_subtitle_prefers_the_artist_then_the_album() {
        let mut model = track();
        assert_eq!(model.subtitle(), "M83");

        model.artist.clear();
        model.album = "Hurry Up, We're Dreaming".to_string();
        assert_eq!(model.subtitle(), "Hurry Up, We're Dreaming");

        model.album.clear();
        assert_eq!(model.subtitle(), "Spotify");
    }

    #[test]
    fn progress_is_clamped_and_needs_a_length() {
        assert!((track().progress() - 84.0 / 238.0).abs() < 0.0001);

        let mut model = track();
        model.length = None;
        assert_eq!(model.progress(), 0.0);

        let mut model = track();
        model.position = Duration::from_secs(10_000);
        assert_eq!(model.progress(), 1.0);
    }

    #[test]
    fn playback_status_is_parsed() {
        assert_eq!(PlaybackStatus::parse("Playing"), PlaybackStatus::Playing);
        assert_eq!(PlaybackStatus::parse("Paused"), PlaybackStatus::Paused);
        assert_eq!(PlaybackStatus::parse("Stopped"), PlaybackStatus::Stopped);
        assert_eq!(PlaybackStatus::parse("unknown"), PlaybackStatus::Stopped);
    }

    fn player(bus: &str, status: PlaybackStatus) -> MediaModel {
        MediaModel {
            player: Some(bus.to_string()),
            title: bus.to_string(),
            status,
            ..MediaModel::default()
        }
    }

    fn picked(players: Vec<MediaModel>) -> Option<String> {
        PlayerPicker::new().pick(players).player
    }

    #[test]
    fn a_playing_player_is_picked() {
        assert_eq!(
            picked(vec![
                player("org.mpris.MediaPlayer2.zed", PlaybackStatus::Paused),
                player("org.mpris.MediaPlayer2.firefox", PlaybackStatus::Playing),
                player("org.mpris.MediaPlayer2.mpd", PlaybackStatus::Stopped),
            ])
            .as_deref(),
            Some("org.mpris.MediaPlayer2.firefox")
        );
    }

    #[test]
    fn a_paused_player_wins_when_nothing_plays() {
        assert_eq!(
            picked(vec![
                player("org.mpris.MediaPlayer2.b", PlaybackStatus::Paused),
                player("org.mpris.MediaPlayer2.a", PlaybackStatus::Stopped),
            ])
            .as_deref(),
            Some("org.mpris.MediaPlayer2.b")
        );
    }

    #[test]
    fn the_first_bus_name_wins_when_nothing_plays_or_pauses() {
        assert_eq!(
            picked(vec![
                player("org.mpris.MediaPlayer2.b", PlaybackStatus::Stopped),
                player("org.mpris.MediaPlayer2.a", PlaybackStatus::Stopped),
            ])
            .as_deref(),
            Some("org.mpris.MediaPlayer2.a")
        );
    }

    #[test]
    fn no_players_pick_an_empty_model() {
        assert_eq!(PlayerPicker::new().pick(Vec::new()), MediaModel::default());
    }

    const SPOTIFY: &str = "org.mpris.MediaPlayer2.spotify";
    const FIREFOX: &str = "org.mpris.MediaPlayer2.firefox";

    #[test]
    fn pausing_the_shown_player_keeps_it() {
        let mut picker = PlayerPicker::new();
        let shown = picker.pick(vec![
            player(SPOTIFY, PlaybackStatus::Playing),
            player(FIREFOX, PlaybackStatus::Paused),
        ]);
        assert_eq!(shown.player.as_deref(), Some(SPOTIFY));

        let shown = picker.pick(vec![
            player(SPOTIFY, PlaybackStatus::Paused),
            player(FIREFOX, PlaybackStatus::Paused),
        ]);
        assert_eq!(shown.player.as_deref(), Some(SPOTIFY));
    }

    #[test]
    fn another_player_starting_takes_over() {
        let mut picker = PlayerPicker::new();
        picker.pick(vec![
            player(SPOTIFY, PlaybackStatus::Paused),
            player(FIREFOX, PlaybackStatus::Paused),
        ]);
        let shown = picker.pick(vec![
            player(SPOTIFY, PlaybackStatus::Playing),
            player(FIREFOX, PlaybackStatus::Paused),
        ]);
        assert_eq!(shown.player.as_deref(), Some(SPOTIFY));
    }

    #[test]
    fn the_most_recently_changed_player_wins_when_the_shown_one_leaves() {
        let mut picker = PlayerPicker::new();
        let mpd = "org.mpris.MediaPlayer2.mpd";
        picker.pick(vec![
            player(SPOTIFY, PlaybackStatus::Playing),
            player(FIREFOX, PlaybackStatus::Paused),
            player(mpd, PlaybackStatus::Stopped),
        ]);
        picker.pick(vec![
            player(SPOTIFY, PlaybackStatus::Playing),
            player(FIREFOX, PlaybackStatus::Paused),
            player(mpd, PlaybackStatus::Paused),
        ]);
        let shown = picker.pick(vec![
            player(FIREFOX, PlaybackStatus::Paused),
            player(mpd, PlaybackStatus::Paused),
        ]);
        assert_eq!(shown.player.as_deref(), Some(mpd));
    }
}
