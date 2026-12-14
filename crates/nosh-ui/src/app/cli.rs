//! What `nosh <command>` asks the running shell to do.

use nosh_core::{
    Command, DimReason, EndpointKind, LayoutPreset, BRIGHTNESS_STEP, DIM_PERCENT, VOLUME_STEP,
};

use nosh_core::{AudioCommand, BrightnessCommand, MonitorCommand};

#[derive(Debug, Clone, PartialEq)]
pub(super) enum StartupAction {
    Menu(String),
    Session,
    QuickSettings,
    Lock,
    Command(Command),
}

impl StartupAction {
    fn command(command: impl Into<Command>) -> Self {
        Self::Command(command.into())
    }
}

pub(super) fn startup_action(arguments: &[std::ffi::OsString]) -> Option<StartupAction> {
    let words: Vec<&str> = arguments
        .iter()
        .filter_map(|argument| argument.to_str())
        .collect();
    let mut index = 1;
    while index < words.len() {
        let word = words[index];
        index += 1;
        if word.starts_with('-') {
            continue;
        }

        match word {
            "menu" => {
                return words
                    .get(index)
                    .map(|id| StartupAction::Menu((*id).to_string()));
            }
            "session" => return Some(StartupAction::Session),
            "quick-settings" => return Some(StartupAction::QuickSettings),
            "lock" => return Some(StartupAction::Lock),
            "volume-up" => {
                return Some(StartupAction::command(AudioCommand::StepVolume(
                    VOLUME_STEP,
                )))
            }
            "volume-down" => {
                return Some(StartupAction::command(AudioCommand::StepVolume(
                    -VOLUME_STEP,
                )))
            }
            "volume-mute" => {
                return Some(StartupAction::command(AudioCommand::ToggleMute(
                    EndpointKind::Sink,
                )))
            }
            "mic-mute" => {
                return Some(StartupAction::command(AudioCommand::ToggleMute(
                    EndpointKind::Source,
                )))
            }
            "brightness-up" => {
                return Some(StartupAction::command(BrightnessCommand::Step(
                    BRIGHTNESS_STEP,
                )))
            }
            "brightness-down" => {
                return Some(StartupAction::command(BrightnessCommand::Step(
                    -BRIGHTNESS_STEP,
                )))
            }
            "brightness-dim" => {
                let reason = match words.get(index).copied() {
                    None => DimReason::Idle,
                    Some(word) => match DimReason::parse(word) {
                        Some(reason) => reason,
                        None => {
                            eprintln!("nosh: unknown dim reason: {word}");
                            return None;
                        }
                    },
                };
                return Some(StartupAction::command(BrightnessCommand::Dim {
                    value: DIM_PERCENT,
                    reason,
                }));
            }
            "brightness-restore" => {
                let reason = match words.get(index).copied() {
                    None => DimReason::Idle,
                    Some(word) => match DimReason::parse(word) {
                        Some(reason) => reason,
                        None => {
                            eprintln!("nosh: unknown dim reason: {word}");
                            return None;
                        }
                    },
                };
                return Some(StartupAction::command(BrightnessCommand::Restore {
                    reason,
                }));
            }
            "monitor-cycle" => {
                let target = words
                    .get(index)
                    .map(|word| (*word).to_string())
                    .unwrap_or_default();
                let mode = words
                    .get(index + 1)
                    .and_then(|word| LayoutPreset::parse(word));
                return Some(StartupAction::command(MonitorCommand::Cycle {
                    target,
                    mode,
                }));
            }
            _ => {
                eprintln!(
                    "Unknown command or failed to handle command. \nIf you intended to start the main instance, it is already running.\n"
                );
                return None;
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_maps_a_menu_id() {
        assert_eq!(
            startup_action(&arguments(&["menu", "wallpapers"])),
            Some(StartupAction::Menu("wallpapers".to_string()))
        );
        assert_eq!(startup_action(&arguments(&["menu"])), None);
    }

    #[test]
    fn the_command_line_opens_the_session_menu() {
        assert_eq!(
            startup_action(&arguments(&["session"])),
            Some(StartupAction::Session)
        );
    }

    #[test]
    fn the_command_line_toggles_quick_settings() {
        assert_eq!(
            startup_action(&arguments(&["quick-settings"])),
            Some(StartupAction::QuickSettings)
        );
    }

    #[test]
    fn the_command_line_locks_the_session() {
        assert_eq!(
            startup_action(&arguments(&["lock"])),
            Some(StartupAction::Lock)
        );
    }

    #[test]
    fn the_command_line_maps_each_command() {
        assert_eq!(
            startup_action(&arguments(&["volume-up"])),
            Some(StartupAction::command(AudioCommand::StepVolume(
                VOLUME_STEP
            )))
        );
        assert_eq!(
            startup_action(&arguments(&["volume-down"])),
            Some(StartupAction::command(AudioCommand::StepVolume(
                -VOLUME_STEP
            )))
        );
        assert_eq!(
            startup_action(&arguments(&["volume-mute"])),
            Some(StartupAction::command(AudioCommand::ToggleMute(
                EndpointKind::Sink
            )))
        );
        assert_eq!(
            startup_action(&arguments(&["mic-mute"])),
            Some(StartupAction::command(AudioCommand::ToggleMute(
                EndpointKind::Source
            )))
        );
        assert_eq!(
            startup_action(&arguments(&["brightness-up"])),
            Some(StartupAction::command(BrightnessCommand::Step(
                BRIGHTNESS_STEP
            )))
        );
        assert_eq!(
            startup_action(&arguments(&["brightness-down"])),
            Some(StartupAction::command(BrightnessCommand::Step(
                -BRIGHTNESS_STEP
            )))
        );
        assert_eq!(
            startup_action(&arguments(&["brightness-dim"])),
            Some(StartupAction::command(BrightnessCommand::Dim {
                value: DIM_PERCENT,
                reason: DimReason::Idle
            }))
        );
        assert_eq!(
            startup_action(&arguments(&["brightness-dim", "lock"])),
            Some(StartupAction::command(BrightnessCommand::Dim {
                value: DIM_PERCENT,
                reason: DimReason::Lock
            }))
        );
        assert_eq!(
            startup_action(&arguments(&["brightness-restore"])),
            Some(StartupAction::command(BrightnessCommand::Restore {
                reason: DimReason::Idle
            }))
        );
    }

    #[test]
    fn the_command_line_maps_monitor_cycle_targets_and_modes() {
        assert_eq!(
            startup_action(&arguments(&["monitor-cycle", "DP-2", "mirror"])),
            Some(StartupAction::command(MonitorCommand::Cycle {
                target: "DP-2".to_string(),
                mode: Some(LayoutPreset::Mirror),
            }))
        );
    }

    #[test]
    fn an_unknown_command_returns_none() {
        assert_eq!(startup_action(&arguments(&["power-profile"])), None);
    }

    fn arguments(words: &[&str]) -> Vec<std::ffi::OsString> {
        std::iter::once(std::ffi::OsString::from("nosh"))
            .chain(words.iter().map(std::ffi::OsString::from))
            .collect()
    }
}
