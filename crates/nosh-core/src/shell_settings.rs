//! Shell settings that the settings window changes.
//!
//! `config.toml` gives the defaults and is never written: it may be linked
//! from a dotfiles repository or the Nix store. What the window changes is kept
//! as overrides in `$XDG_STATE_HOME/nosh/settings.toml`, which holds only the
//! values that differ from the defaults at the time they were saved.
//!
//! Both files use the same sections:
//!
//! ```toml
//! [notifications]
//! position = "top-right"
//!
//! [quick_settings]
//! hidden = ["vpn", "airplane"]
//! ```

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::monitors::Corner;

/// A control in the quick settings toggle grid, in the order of the grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum QuickToggle {
    Network,
    Bluetooth,
    Vpn,
    KdeConnect,
    PowerProfile,
    Airplane,
    DoNotDisturb,
    Caffeine,
}

impl QuickToggle {
    pub const ALL: [Self; 8] = [
        Self::Network,
        Self::Bluetooth,
        Self::Vpn,
        Self::KdeConnect,
        Self::PowerProfile,
        Self::Airplane,
        Self::DoNotDisturb,
        Self::Caffeine,
    ];

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "network" | "wifi" => Some(Self::Network),
            "bluetooth" => Some(Self::Bluetooth),
            "vpn" => Some(Self::Vpn),
            "kdeconnect" | "kde-connect" => Some(Self::KdeConnect),
            "power-profile" | "power-profiles" | "power" => Some(Self::PowerProfile),
            "airplane" => Some(Self::Airplane),
            "dnd" | "do-not-disturb" => Some(Self::DoNotDisturb),
            "caffeine" => Some(Self::Caffeine),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::Bluetooth => "bluetooth",
            Self::Vpn => "vpn",
            Self::KdeConnect => "kdeconnect",
            Self::PowerProfile => "power-profile",
            Self::Airplane => "airplane",
            Self::DoNotDisturb => "dnd",
            Self::Caffeine => "caffeine",
        }
    }
}

/// The settings in effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellSettings {
    /// The corner notification cards stack in.
    pub notifications: Corner,
    /// Quick settings toggles that are not shown.
    pub hidden_toggles: BTreeSet<QuickToggle>,
}

impl Default for ShellSettings {
    fn default() -> Self {
        Self {
            notifications: Corner::TopRight,
            hidden_toggles: BTreeSet::new(),
        }
    }
}

/// What one file sets. A field left out keeps the value below it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SettingsLayer {
    pub notifications: Option<Corner>,
    pub hidden_toggles: Option<BTreeSet<QuickToggle>>,
}

impl SettingsLayer {
    pub fn is_empty(&self) -> bool {
        self.notifications.is_none() && self.hidden_toggles.is_none()
    }

    /// `settings` with this layer on top.
    pub fn over(&self, settings: &ShellSettings) -> ShellSettings {
        ShellSettings {
            notifications: self.notifications.unwrap_or(settings.notifications),
            hidden_toggles: self
                .hidden_toggles
                .clone()
                .unwrap_or_else(|| settings.hidden_toggles.clone()),
        }
    }

    /// The layer that turns `defaults` into `chosen`, holding only what
    /// differs.
    pub fn between(defaults: &ShellSettings, chosen: &ShellSettings) -> Self {
        Self {
            notifications: (chosen.notifications != defaults.notifications)
                .then_some(chosen.notifications),
            hidden_toggles: (chosen.hidden_toggles != defaults.hidden_toggles)
                .then(|| chosen.hidden_toggles.clone()),
        }
    }
}

#[derive(Deserialize, Serialize, Default)]
struct SettingsFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notifications: Option<NotificationsSection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quick_settings: Option<QuickSettingsSection>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct NotificationsSection {
    #[serde(skip_serializing_if = "Option::is_none")]
    position: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct QuickSettingsSection {
    #[serde(skip_serializing_if = "Option::is_none")]
    hidden: Option<Vec<String>>,
}

/// Reads one settings file. Other sections of the file are left to other
/// readers.
pub fn parse_settings_layer(text: &str) -> Result<SettingsLayer, String> {
    let file: SettingsFile = toml::from_str(text).map_err(|error| error.to_string())?;
    let mut layer = SettingsLayer::default();
    if let Some(value) = file.notifications.and_then(|section| section.position) {
        layer.notifications = Some(Corner::parse(&value).ok_or_else(|| {
            format!(
                "notifications.position: unknown corner {value:?} \
                 (expected top-left, top-right, bottom-left or bottom-right)"
            )
        })?);
    }
    if let Some(names) = file.quick_settings.and_then(|section| section.hidden) {
        let hidden = names
            .iter()
            .map(|name| {
                QuickToggle::parse(name).ok_or_else(|| {
                    format!(
                        "quick_settings.hidden: unknown toggle {name:?} (expected network, \
                         bluetooth, vpn, kdeconnect, power-profile, airplane, dnd or caffeine)"
                    )
                })
            })
            .collect::<Result<BTreeSet<_>, _>>()?;
        layer.hidden_toggles = Some(hidden);
    }
    Ok(layer)
}

fn render_settings_layer(layer: &SettingsLayer) -> Result<String, String> {
    let file = SettingsFile {
        notifications: layer.notifications.map(|corner| NotificationsSection {
            position: Some(corner.as_str().to_string()),
        }),
        quick_settings: layer
            .hidden_toggles
            .as_ref()
            .map(|hidden| QuickSettingsSection {
                hidden: Some(
                    hidden
                        .iter()
                        .map(|toggle| toggle.as_str().to_string())
                        .collect(),
                ),
            }),
    };
    let body = toml::to_string(&file).map_err(|error| error.to_string())?;
    Ok(format!(
        "# Written by the nosh settings window. Values here override config.toml.\n\
         # Delete this file to go back to config.toml.\n\n{body}"
    ))
}

fn read_layer(path: &Path) -> Result<SettingsLayer, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            parse_settings_layer(&text).map_err(|error| format!("{}: {error}", path.display()))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(SettingsLayer::default()),
        Err(error) => Err(format!("cannot read {}: {error}", path.display())),
    }
}

/// The settings from `config.toml`, before any override.
pub fn load_default_settings(config: &Path) -> Result<ShellSettings, String> {
    Ok(read_layer(config)?.over(&ShellSettings::default()))
}

/// The overrides the settings window saved.
pub fn load_settings_overrides(overrides: &Path) -> Result<SettingsLayer, String> {
    read_layer(overrides)
}

/// Saves what `chosen` changes from `defaults`. With nothing changed the
/// overrides file is removed, so the defaults apply in full again.
///
/// The text goes to a temporary file that then replaces the real one, so a
/// crash never leaves half a file.
pub fn save_settings_overrides(
    overrides: &Path,
    defaults: &ShellSettings,
    chosen: &ShellSettings,
) -> Result<(), String> {
    let layer = SettingsLayer::between(defaults, chosen);
    if layer.is_empty() {
        return match std::fs::remove_file(overrides) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("cannot remove {}: {error}", overrides.display())),
        };
    }

    if let Some(directory) = overrides.parent() {
        std::fs::create_dir_all(directory)
            .map_err(|error| format!("cannot create {}: {error}", directory.display()))?;
    }
    let text = render_settings_layer(&layer)?;
    let mut temporary = overrides.to_path_buf().into_os_string();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    std::fs::write(&temporary, text)
        .map_err(|error| format!("cannot write {}: {error}", temporary.display()))?;
    std::fs::rename(&temporary, overrides).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        format!("cannot replace {}: {error}", overrides.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hidden(toggles: &[QuickToggle]) -> BTreeSet<QuickToggle> {
        toggles.iter().copied().collect()
    }

    #[test]
    fn a_file_without_the_sections_sets_nothing() {
        assert_eq!(parse_settings_layer(""), Ok(SettingsLayer::default()));
        assert_eq!(
            parse_settings_layer("[panel_feed]\ncommand = [\"x\"]\n"),
            Ok(SettingsLayer::default())
        );
    }

    #[test]
    fn the_sections_set_both_values() {
        let layer = parse_settings_layer(
            "[notifications]\nposition = \"bottom-left\"\n\n\
             [quick_settings]\nhidden = [\"vpn\", \"airplane\"]\n",
        )
        .unwrap();
        assert_eq!(layer.notifications, Some(Corner::BottomLeft));
        assert_eq!(
            layer.hidden_toggles,
            Some(hidden(&[QuickToggle::Vpn, QuickToggle::Airplane]))
        );
    }

    #[test]
    fn unknown_values_and_keys_are_errors() {
        assert!(parse_settings_layer("[notifications]\nposition = \"middle\"\n").is_err());
        assert!(parse_settings_layer("[quick_settings]\nhidden = [\"radio\"]\n").is_err());
        assert!(parse_settings_layer("[quick_settings]\nposition = \"left\"\n").is_err());
    }

    #[test]
    fn every_toggle_name_round_trips() {
        for toggle in QuickToggle::ALL {
            assert_eq!(QuickToggle::parse(toggle.as_str()), Some(toggle));
        }
    }

    #[test]
    fn overrides_win_and_missing_fields_fall_through() {
        let defaults = ShellSettings {
            notifications: Corner::TopLeft,
            hidden_toggles: hidden(&[QuickToggle::Vpn]),
        };
        let layer = SettingsLayer {
            notifications: Some(Corner::BottomRight),
            hidden_toggles: None,
        };
        let settings = layer.over(&defaults);
        assert_eq!(settings.notifications, Corner::BottomRight);
        assert_eq!(settings.hidden_toggles, hidden(&[QuickToggle::Vpn]));
    }

    #[test]
    fn the_layer_between_holds_only_differences() {
        let defaults = ShellSettings::default();
        let chosen = ShellSettings {
            hidden_toggles: hidden(&[QuickToggle::Airplane]),
            ..defaults.clone()
        };
        let layer = SettingsLayer::between(&defaults, &chosen);
        assert_eq!(layer.notifications, None);
        assert_eq!(layer.over(&defaults), chosen);
        assert!(SettingsLayer::between(&defaults, &defaults).is_empty());
    }

    #[test]
    fn saving_writes_differences_and_removes_an_empty_file() {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("config.toml");
        let config_text = "# mine\n[notifications]\nposition = \"top-left\"\n";
        std::fs::write(&config, config_text).unwrap();
        let overrides = directory.path().join("state").join("settings.toml");

        let defaults = load_default_settings(&config).unwrap();
        assert_eq!(defaults.notifications, Corner::TopLeft);

        let chosen = ShellSettings {
            notifications: Corner::BottomLeft,
            hidden_toggles: hidden(&[QuickToggle::Vpn, QuickToggle::Airplane]),
        };
        save_settings_overrides(&overrides, &defaults, &chosen).unwrap();
        let layer = load_settings_overrides(&overrides).unwrap();
        assert_eq!(layer.over(&defaults), chosen);
        assert!(!directory.path().join("state/settings.toml.tmp").exists());
        // The config is never written.
        assert_eq!(std::fs::read_to_string(&config).unwrap(), config_text);

        save_settings_overrides(&overrides, &defaults, &defaults).unwrap();
        assert!(!overrides.exists());
        assert_eq!(
            load_settings_overrides(&overrides),
            Ok(SettingsLayer::default())
        );
    }
}
