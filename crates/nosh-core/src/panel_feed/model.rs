use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

pub const MAX_CARDS: usize = 8;
pub const MAX_POINTS: usize = 4096;
const MAX_TEXT_CHARS: usize = 64;
pub const DEFAULT_WINDOW: Duration = Duration::from_secs(60 * 60);
const MIN_WINDOW: Duration = Duration::from_secs(60);
const MAX_WINDOW: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Debug, Clone, PartialEq)]
pub struct FeedSnapshot {
    pub title: Option<String>,
    pub message: Option<String>,
    pub unit: String,
    pub window: Duration,
    pub cards: Vec<FeedCard>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FeedCard {
    pub id: String,
    pub label: String,
    pub value: String,
    pub tooltip: Option<String>,
    pub history: Vec<FeedPoint>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FeedPoint {
    pub at: SystemTime,
    pub value: f64,
}

#[derive(Deserialize)]
struct RawSnapshot {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    unit: Option<String>,
    #[serde(default)]
    window: Option<f64>,
    #[serde(default)]
    cards: Vec<RawCard>,
}

#[derive(Deserialize)]
struct RawCard {
    #[serde(default)]
    id: Option<Scalar>,
    label: String,
    value: Scalar,
    #[serde(default)]
    tooltip: Option<String>,
    #[serde(default)]
    history: Vec<(f64, f64)>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Scalar {
    Text(String),
    Number(serde_json::Number),
}

impl Scalar {
    fn into_text(self) -> String {
        match self {
            Self::Text(text) => text,
            Self::Number(number) => number.to_string(),
        }
    }
}

pub fn parse_snapshot(line: &str) -> Result<FeedSnapshot, String> {
    let raw: RawSnapshot = serde_json::from_str(line).map_err(|error| error.to_string())?;

    // Clamped as seconds first: `from_secs_f64` panics on values that do not
    // fit a `Duration`, and the script may print anything.
    let window = raw
        .window
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .map_or(DEFAULT_WINDOW, |seconds| {
            Duration::from_secs_f64(
                seconds.clamp(MIN_WINDOW.as_secs_f64(), MAX_WINDOW.as_secs_f64()),
            )
        });

    let cards = raw
        .cards
        .into_iter()
        .take(MAX_CARDS)
        .map(|card| {
            let label = clean(&card.label);
            FeedCard {
                id: card
                    .id
                    .map(|id| clean(&id.into_text()))
                    .unwrap_or_else(|| label.clone()),
                label,
                value: clean(&card.value.into_text()),
                tooltip: card.tooltip.as_deref().map(clean).filter(|t| !t.is_empty()),
                history: points(card.history),
            }
        })
        .collect();

    Ok(FeedSnapshot {
        title: raw.title.as_deref().map(clean).filter(|t| !t.is_empty()),
        message: raw.message.as_deref().map(clean).filter(|t| !t.is_empty()),
        unit: raw.unit.as_deref().map(clean).unwrap_or_default(),
        window,
        cards,
    })
}

fn points(raw: Vec<(f64, f64)>) -> Vec<FeedPoint> {
    let mut points: Vec<FeedPoint> = raw
        .into_iter()
        .filter(|(_, value)| value.is_finite())
        .filter_map(|(at, value)| {
            let offset = Duration::try_from_secs_f64(at).ok()?;
            Some(FeedPoint {
                at: UNIX_EPOCH.checked_add(offset)?,
                value,
            })
        })
        .collect();
    points.sort_by_key(|point| point.at);
    if points.len() > MAX_POINTS {
        points.drain(..points.len() - MAX_POINTS);
    }
    points
}

fn clean(text: &str) -> String {
    text.trim()
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_TEXT_CHARS)
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PanelFeedConfig {
    pub command: Option<Vec<String>>,
    pub working_dir: Option<PathBuf>,
}

#[derive(Deserialize)]
struct ConfigFile {
    #[serde(default)]
    panel_feed: Option<FeedSection>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FeedSection {
    command: Vec<String>,
}

pub fn load_panel_feed_config(config_dir: &Path) -> Result<PanelFeedConfig, String> {
    let path = config_dir.join("config.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PanelFeedConfig::default())
        }
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    parse_panel_feed_config(&text, config_dir)
        .map_err(|error| format!("{}: {error}", path.display()))
}

pub fn parse_panel_feed_config(text: &str, config_dir: &Path) -> Result<PanelFeedConfig, String> {
    let file: ConfigFile = toml::from_str(text).map_err(|error| error.to_string())?;
    let Some(section) = file.panel_feed else {
        return Ok(PanelFeedConfig::default());
    };
    if section
        .command
        .first()
        .is_none_or(|program| program.is_empty())
    {
        return Err("panel_feed.command needs a program".to_string());
    }
    Ok(PanelFeedConfig {
        command: Some(section.command),
        working_dir: Some(config_dir.to_path_buf()),
    })
}

pub fn resolve_program(program: &str, working_dir: Option<&Path>, home: Option<&Path>) -> PathBuf {
    if let (Some(rest), Some(home)) = (program.strip_prefix("~/"), home) {
        return home.join(rest);
    }
    let path = Path::new(program);
    match working_dir {
        Some(directory) if path.is_relative() && program.contains('/') => directory.join(path),
        _ => path.to_path_buf(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelFeedCommand {
    Opened,
    Closed,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PanelFeedEvent {
    Snapshot(FeedSnapshot),
    Unavailable,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    #[test]
    fn a_full_snapshot_parses() {
        let snapshot = parse_snapshot(
            r#"{"title":"Temperature","unit":"°","window":1800,"cards":[
                {"id":1,"label":"Bedroom","value":"19.7°","history":[[200,19.8],[100,19.6]]},
                {"label":"Kitchen","value":18,"tooltip":"Kitchen: 18 °C"}
            ],"future_field":true}"#,
        )
        .unwrap();
        assert_eq!(snapshot.title.as_deref(), Some("Temperature"));
        assert_eq!(snapshot.unit, "°");
        assert_eq!(snapshot.window, Duration::from_secs(1800));
        assert_eq!(snapshot.cards[0].id, "1");
        assert_eq!(
            snapshot.cards[0].history,
            vec![
                FeedPoint {
                    at: at(100),
                    value: 19.6
                },
                FeedPoint {
                    at: at(200),
                    value: 19.8
                },
            ]
        );
        assert_eq!(snapshot.cards[1].id, "Kitchen");
        assert_eq!(snapshot.cards[1].value, "18");
        assert_eq!(snapshot.cards[1].tooltip.as_deref(), Some("Kitchen: 18 °C"));
    }

    #[test]
    fn an_empty_object_is_a_snapshot_without_cards() {
        let snapshot = parse_snapshot("{}").unwrap();
        assert!(snapshot.cards.is_empty());
        assert_eq!(snapshot.title, None);
        assert_eq!(snapshot.window, DEFAULT_WINDOW);
    }

    #[test]
    fn bad_input_is_an_error() {
        assert!(parse_snapshot("not json").is_err());
        assert!(parse_snapshot(r#"{"cards":[{"value":"1"}]}"#).is_err());
        assert!(
            parse_snapshot(r#"{"cards":[{"label":"a","value":1,"history":[[1,1e400]]}]}"#).is_err()
        );
    }

    #[test]
    fn out_of_range_numbers_do_not_panic() {
        let snapshot = parse_snapshot(
            r#"{"window":1e300,"cards":[{"label":"a","value":1,"history":[[1e300,1],[1e19,2],[-5,3],[100,4]]}]}"#,
        )
        .unwrap();
        assert_eq!(snapshot.window, MAX_WINDOW);
        assert_eq!(
            snapshot.cards[0].history,
            vec![FeedPoint {
                at: at(100),
                value: 4.0
            }]
        );
    }

    #[test]
    fn untrusted_values_are_bounded() {
        let long = "x".repeat(500);
        let cards: Vec<String> = (0..20)
            .map(|i| format!(r#"{{"label":"{long}\u0007","value":{i},"history":[[-5,1],[2,3]]}}"#))
            .collect();
        let line = format!(r#"{{"window":1e12,"cards":[{}]}}"#, cards.join(","));
        let snapshot = parse_snapshot(&line).unwrap();
        assert_eq!(snapshot.cards.len(), MAX_CARDS);
        assert_eq!(snapshot.cards[0].label.chars().count(), MAX_TEXT_CHARS);
        assert!(!snapshot.cards[0].label.contains('\u{7}'));
        assert_eq!(snapshot.window, MAX_WINDOW);
        assert_eq!(
            snapshot.cards[0].history,
            vec![FeedPoint {
                at: at(2),
                value: 3.0
            }]
        );
    }

    #[test]
    fn the_config_section_is_optional() {
        let dir = Path::new("/cfg");
        assert_eq!(
            parse_panel_feed_config("", dir).unwrap(),
            PanelFeedConfig::default()
        );
        assert_eq!(
            parse_panel_feed_config("[other]\nkey = 1\n", dir).unwrap(),
            PanelFeedConfig::default()
        );
        let config =
            parse_panel_feed_config("[panel_feed]\ncommand = [\"feeds/x.py\", \"-v\"]\n", dir)
                .unwrap();
        assert_eq!(
            config.command,
            Some(vec!["feeds/x.py".to_string(), "-v".to_string()])
        );
        assert_eq!(config.working_dir.as_deref(), Some(dir));
    }

    #[test]
    fn a_bad_config_section_is_an_error() {
        let dir = Path::new("/cfg");
        assert!(parse_panel_feed_config("[panel_feed]\ncommand = []\n", dir).is_err());
        assert!(parse_panel_feed_config("[panel_feed]\ncmd = [\"x\"]\n", dir).is_err());
    }

    #[test]
    fn programs_resolve_against_home_and_the_config_dir() {
        let dir = Some(Path::new("/cfg"));
        let home = Some(Path::new("/home/me"));
        assert_eq!(
            resolve_program("~/bin/f", dir, home),
            Path::new("/home/me/bin/f")
        );
        assert_eq!(
            resolve_program("feeds/f.py", dir, home),
            Path::new("/cfg/feeds/f.py")
        );
        assert_eq!(resolve_program("/opt/f", dir, home), Path::new("/opt/f"));
        assert_eq!(resolve_program("python3", dir, home), Path::new("python3"));
    }
}
