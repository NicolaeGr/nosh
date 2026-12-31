use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_channel::Receiver;
use serde::Deserialize;
use time::OffsetDateTime;
use tokio::process::Command as ProcessCommand;

use crate::event::Emitter;

const RECENT_ENDPOINT: &str = "https://vozduh.electrolit.biz/v1/recentMetrics";
const HISTORY_ENDPOINT: &str = "https://vozduh.electrolit.biz/v1/metrics";
const TEMPERATURE_TYPE: i64 = 1;
const REQUEST_TIMEOUT_SECS: u64 = 10;
const HISTORY_LIMIT: usize = 1000;
const MAX_HISTORY_POINTS: usize = 4096;
pub const TEMPERATURE_WINDOW: Duration = Duration::from_secs(60 * 60);
const MAX_TEMPERATURE_WINDOW: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TempsConfig {
    pub enabled: bool,
    pub url: Option<String>,
    pub history: Duration,
}

impl Default for TempsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            url: None,
            history: TEMPERATURE_WINDOW,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TempsCommand {
    Refresh,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TempsEvent {
    Snapshot(TemperatureSnapshot),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TemperaturePoint {
    pub at: SystemTime,
    pub value: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TemperatureCard {
    pub id: String,
    pub label: String,
    pub value: String,
    pub tooltip: Option<String>,
    pub history: Vec<TemperaturePoint>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TemperatureSnapshot {
    pub title: Option<String>,
    pub message: Option<String>,
    pub unit: String,
    pub window: Duration,
    pub cards: Vec<TemperatureCard>,
}

#[derive(Debug, Deserialize)]
struct ApiResponse {
    result: bool,
    data: Option<Vec<MetricRow>>,
}

#[derive(Debug, Clone, Deserialize)]
struct MetricRow {
    #[serde(rename = "deviceId")]
    device_id: serde_json::Number,
    #[serde(rename = "deviceName")]
    device_name: String,
    value: f64,
    #[serde(rename = "type")]
    metric_type: i64,
    #[serde(rename = "recordedAt")]
    recorded_at: String,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum HistoryDuration {
    Seconds(u64),
    Text(String),
}

impl HistoryDuration {
    fn into_duration(self) -> Result<Duration, String> {
        match self {
            Self::Seconds(seconds) => duration_from_seconds(seconds),
            Self::Text(text) => parse_duration(&text),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TempsSection {
    enabled: bool,
    url: Option<String>,
    history: Option<HistoryDuration>,
}

#[derive(Debug, Default, Deserialize)]
struct ConfigFile {
    temps: Option<TempsSection>,
}

pub fn load_temps_config(config_dir: &Path) -> Result<TempsConfig, String> {
    let path = config_dir.join("config.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(TempsConfig::default());
        }
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    parse_temps_config(&text).map_err(|error| format!("{}: {error}", path.display()))
}

fn parse_temps_config(text: &str) -> Result<TempsConfig, String> {
    let file: ConfigFile = toml::from_str(text).map_err(|error| error.to_string())?;
    let Some(section) = file.temps else {
        return Ok(TempsConfig::default());
    };
    let history = section
        .history
        .map(HistoryDuration::into_duration)
        .transpose()?
        .unwrap_or(TEMPERATURE_WINDOW);
    Ok(TempsConfig {
        enabled: section.enabled,
        url: section.url,
        history,
    })
}

fn parse_duration(text: &str) -> Result<Duration, String> {
    let text = text.trim();
    let split = text
        .find(|character: char| character.is_ascii_alphabetic())
        .unwrap_or(text.len());
    let (amount, unit) = text.split_at(split);
    let amount: u64 = amount
        .parse()
        .map_err(|_| format!("invalid history duration `{text}`"))?;
    let seconds = match unit.to_ascii_lowercase().as_str() {
        "" | "s" => Some(amount),
        "m" => amount.checked_mul(60),
        "h" => amount.checked_mul(60 * 60),
        "d" => amount.checked_mul(24 * 60 * 60),
        _ => return Err(format!("invalid history duration `{text}`")),
    }
    .ok_or_else(|| format!("history duration `{text}` is too large"))?;
    duration_from_seconds(seconds)
}

fn duration_from_seconds(seconds: u64) -> Result<Duration, String> {
    if seconds == 0 || seconds > MAX_TEMPERATURE_WINDOW.as_secs() {
        return Err("history duration must be between 1 second and 7 days".into());
    }
    Ok(Duration::from_secs(seconds))
}

pub struct TempsService {
    config: TempsConfig,
    cached: Option<TemperatureSnapshot>,
}

impl TempsService {
    pub fn new(config: TempsConfig) -> Self {
        Self {
            config,
            cached: None,
        }
    }

    pub async fn run(
        mut self,
        commands: Receiver<TempsCommand>,
        events: impl Into<Emitter<TempsEvent>>,
    ) {
        let events = events.into();
        if !self.config.enabled {
            while commands.recv().await.is_ok() {}
            return;
        }

        while commands.recv().await.is_ok() {
            let snapshot = self.refresh().await;
            if events.send(TempsEvent::Snapshot(snapshot)).await.is_err() {
                return;
            }
        }
    }

    async fn refresh(&mut self) -> TemperatureSnapshot {
        match self.fetch().await {
            Ok(snapshot) => {
                self.cached = Some(snapshot.clone());
                snapshot
            }
            Err(error) => {
                tracing::warn!(%error, "temperatures fetch failed");
                self.cached
                    .clone()
                    .unwrap_or_else(|| unavailable(self.config.history))
            }
        }
    }

    async fn fetch(&self) -> Result<TemperatureSnapshot, String> {
        let recent_url = self
            .config
            .url
            .clone()
            .unwrap_or_else(|| RECENT_ENDPOINT.into());
        let since = OffsetDateTime::now_utc()
            .checked_sub(
                time::Duration::try_from(self.config.history)
                    .map_err(|_| "history duration is too large".to_string())?,
            )
            .ok_or_else(|| "history duration is too large".to_string())?
            .format(&time::format_description::well_known::Rfc3339)
            .map_err(|error| error.to_string())?;
        let history_url = history_url(&recent_url, &since);
        let (recent, history) = tokio::join!(fetch_rows(&recent_url), fetch_rows(&history_url));
        let recent = recent?;
        let history = match history {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "temperature history fetch failed");
                vec![]
            }
        };
        Ok(build_snapshot(
            recent,
            history,
            SystemTime::now(),
            self.config.history,
        ))
    }
}

async fn fetch_rows(url: &str) -> Result<Vec<MetricRow>, String> {
    let output = ProcessCommand::new("curl")
        .arg("-sS")
        .arg("--max-time")
        .arg(REQUEST_TIMEOUT_SECS.to_string())
        .arg(url)
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|error| format!("cannot run curl: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "curl: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    parse_rows(&output.stdout)
}

fn history_url(recent_url: &str, since: &str) -> String {
    let query = format!("type={TEMPERATURE_TYPE}&limit={HISTORY_LIMIT}&from={since}");
    match recent_url.strip_suffix("/recentMetrics") {
        Some(base) => format!("{base}/metrics?{query}"),
        None => format!("{HISTORY_ENDPOINT}?{query}"),
    }
}

fn parse_rows(bytes: &[u8]) -> Result<Vec<MetricRow>, String> {
    let response: ApiResponse = serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
    if !response.result {
        return Err("server reported a failure".into());
    }
    Ok(response.data.unwrap_or_default())
}

fn parse_timestamp(text: &str) -> Result<SystemTime, String> {
    let timestamp = OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339)
        .map_err(|error| error.to_string())?;
    let seconds = timestamp.unix_timestamp();
    if seconds < 0 {
        return Err("timestamp is before the Unix epoch".into());
    }
    UNIX_EPOCH
        .checked_add(Duration::new(seconds as u64, timestamp.nanosecond()))
        .ok_or_else(|| "timestamp is out of range".into())
}

fn build_snapshot(
    mut recent: Vec<MetricRow>,
    history: Vec<MetricRow>,
    now: SystemTime,
    window: Duration,
) -> TemperatureSnapshot {
    let cutoff = now.checked_sub(window).unwrap_or(UNIX_EPOCH);
    let mut histories: BTreeMap<String, Vec<TemperaturePoint>> = BTreeMap::new();
    for row in history {
        if row.metric_type != TEMPERATURE_TYPE {
            continue;
        }
        let Ok(at) = parse_timestamp(&row.recorded_at) else {
            continue;
        };
        if at < cutoff {
            continue;
        }
        histories
            .entry(row.device_id.to_string())
            .or_default()
            .push(TemperaturePoint {
                at,
                value: row.value,
            });
    }
    for points in histories.values_mut() {
        normalize_points(points);
    }

    recent.retain(|row| row.metric_type == TEMPERATURE_TYPE);
    recent.sort_by_key(|row| row.device_id.as_u64().unwrap_or(u64::MAX));
    let cards = recent
        .into_iter()
        .map(|row| {
            let id = row.device_id.to_string();
            let mut points = histories.remove(&id).unwrap_or_default();
            if let Ok(at) = parse_timestamp(&row.recorded_at) {
                if at >= cutoff && !points.iter().any(|point| point.at == at) {
                    points.push(TemperaturePoint {
                        at,
                        value: row.value,
                    });
                    normalize_points(&mut points);
                }
            }
            let label = row.device_name;
            let value = row.value;
            TemperatureCard {
                id,
                label: label.clone(),
                value: format!("{:.1}°", value),
                tooltip: Some(format!("{label}: {value:.1} °C")),
                history: points,
            }
        })
        .collect();
    TemperatureSnapshot {
        title: Some("Temperature".into()),
        message: None,
        unit: "°".into(),
        window,
        cards,
    }
}

fn normalize_points(points: &mut Vec<TemperaturePoint>) {
    points.sort_by_key(|point| point.at);
    points.dedup_by_key(|point| point.at);
    if points.len() > MAX_HISTORY_POINTS {
        points.drain(..points.len() - MAX_HISTORY_POINTS);
    }
}

fn unavailable(window: Duration) -> TemperatureSnapshot {
    TemperatureSnapshot {
        title: Some("Temperature".into()),
        message: Some("Not Available".into()),
        unit: "°".into(),
        window,
        cards: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_supports_history_durations_and_url_overrides() {
        let default = parse_temps_config("").unwrap();
        assert_eq!(default, TempsConfig::default());
        assert_eq!(default.history, TEMPERATURE_WINDOW);

        let config = parse_temps_config(
            "[temps]\nenabled = true\nhistory = \"30m\"\nurl = \"https://example.com/recentMetrics\"\n",
        )
        .unwrap();
        assert!(config.enabled);
        assert_eq!(config.history, Duration::from_secs(30 * 60));
        assert_eq!(
            config.url.as_deref(),
            Some("https://example.com/recentMetrics")
        );
        assert_eq!(
            history_url(config.url.as_deref().unwrap(), "2026-12-31T20:03:08Z"),
            "https://example.com/metrics?type=1&limit=1000&from=2026-12-31T20:03:08Z"
        );
        assert_eq!(
            parse_temps_config("[temps]\nhistory = 3600")
                .unwrap()
                .history,
            TEMPERATURE_WINDOW
        );
        assert!(parse_temps_config("[temps]\nhistory = \"0s\"").is_err());
        assert!(parse_temps_config("[temps]\nhistory = \"8d\"").is_err());
    }

    #[test]
    fn response_builds_cards_with_per_room_history() {
        let recent = parse_rows(
            br#"{"result":true,"data":[
                {"deviceId":1,"deviceName":"Bedroom","value":19.73,"type":1,"recordedAt":"2026-12-31T21:02:35.483748Z"},
                {"deviceId":2,"deviceName":"Hall","value":50,"type":2,"recordedAt":"2026-12-31T21:02:35Z"}
            ]}"#,
        )
        .unwrap();
        let history = parse_rows(
            br#"{"result":true,"data":[
                {"deviceId":1,"deviceName":"Bedroom","value":19.6,"type":1,"recordedAt":"2026-12-31T21:01:00Z"},
                {"deviceId":1,"deviceName":"Bedroom","value":19.7,"type":1,"recordedAt":"2026-12-31T21:02:35.483748Z"},
                {"deviceId":1,"deviceName":"Bedroom","value":18,"type":1,"recordedAt":"2026-12-31T19:00:00Z"}
            ]}"#,
        )
        .unwrap();
        let now = parse_timestamp("2026-12-31T21:03:08Z").unwrap();
        let snapshot = build_snapshot(recent.clone(), history.clone(), now, TEMPERATURE_WINDOW);
        assert_eq!(snapshot.title.as_deref(), Some("Temperature"));
        assert_eq!(snapshot.window, TEMPERATURE_WINDOW);
        assert_eq!(snapshot.cards.len(), 1);
        let card = &snapshot.cards[0];
        assert_eq!(card.id, "1");
        assert_eq!(card.label, "Bedroom");
        assert_eq!(card.value, "19.7°");
        assert_eq!(card.tooltip.as_deref(), Some("Bedroom: 19.7 °C"));
        assert_eq!(card.history.len(), 2);
        assert_eq!(card.history[0].value, 19.6);
        assert_eq!(card.history[1].value, 19.7);

        let short = build_snapshot(recent, history, now, Duration::from_secs(90));
        assert_eq!(short.window, Duration::from_secs(90));
        assert_eq!(short.cards[0].history.len(), 1);
    }

    #[test]
    fn server_failure_is_an_error() {
        assert!(parse_rows(br#"{"result":false}"#).is_err());
    }
}
