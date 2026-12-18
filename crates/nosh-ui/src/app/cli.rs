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
    Settings,
    /// Restart the running shell, which reads every config file again.
    Reload,
    Lock,
    Command(Command),
}

impl StartupAction {
    fn command(command: impl Into<Command>) -> Self {
        Self::Command(command.into())
    }
}

/// Maps a command line to what the running shell should do. `None` means
/// there is nothing to do beyond starting (or raising) the shell.
///
/// The process that typed the command already rejected a bad command line
/// (see `validate_arguments` in `main.rs`), so a mistake seen here came from
/// another nosh version; it is logged and ignored.
pub(super) fn startup_action(arguments: &[std::ffi::OsString]) -> Option<StartupAction> {
    let words = crate::command_words(arguments);
    if let Err(message) = crate::validate_words(&words) {
        tracing::warn!("ignoring a forwarded command line: {message}");
        return None;
    }
    let (command, rest) = words.split_first()?;
    let reason = || {
        rest.first()
            .and_then(|word| DimReason::parse(word))
            .unwrap_or(DimReason::Idle)
    };

    let action = match *command {
        "menu" => StartupAction::Menu(rest.first()?.to_string()),
        "session" => StartupAction::Session,
        "quick-settings" => StartupAction::QuickSettings,
        "settings" => StartupAction::Settings,
        "reload" => StartupAction::Reload,
        "lock" => StartupAction::Lock,
        "volume-up" => StartupAction::command(AudioCommand::StepVolume(VOLUME_STEP)),
        "volume-down" => StartupAction::command(AudioCommand::StepVolume(-VOLUME_STEP)),
        "volume-mute" => StartupAction::command(AudioCommand::ToggleMute(EndpointKind::Sink)),
        "mic-mute" => StartupAction::command(AudioCommand::ToggleMute(EndpointKind::Source)),
        "brightness-up" => StartupAction::command(BrightnessCommand::Step(BRIGHTNESS_STEP)),
        "brightness-down" => StartupAction::command(BrightnessCommand::Step(-BRIGHTNESS_STEP)),
        "brightness-dim" => StartupAction::command(BrightnessCommand::Dim {
            value: DIM_PERCENT,
            reason: reason(),
        }),
        "brightness-restore" => {
            StartupAction::command(BrightnessCommand::Restore { reason: reason() })
        }
        "monitor-cycle" => StartupAction::command(MonitorCommand::Cycle {
            target: rest
                .first()
                .map(|word| word.to_string())
                .unwrap_or_default(),
            mode: rest.get(1).and_then(|word| LayoutPreset::parse(word)),
        }),
        // validate_words accepts only the commands above.
        _ => return None,
    };
    Some(action)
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
    fn the_command_line_opens_settings_and_reloads() {
        assert_eq!(
            startup_action(&arguments(&["settings"])),
            Some(StartupAction::Settings)
        );
        assert_eq!(
            startup_action(&arguments(&["reload"])),
            Some(StartupAction::Reload)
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
    fn an_unknown_command_or_a_bad_argument_returns_none() {
        assert_eq!(startup_action(&arguments(&["power-profile"])), None);
        assert_eq!(startup_action(&arguments(&["brightness-dim", "nap"])), None);
        assert_eq!(startup_action(&arguments(&["menu", ""])), None);
    }

    #[test]
    fn flags_before_the_command_are_skipped() {
        assert_eq!(
            startup_action(&arguments(&["--verbose", "lock"])),
            Some(StartupAction::Lock)
        );
    }

    #[test]
    fn every_accepted_command_maps_to_an_action() {
        for command in [
            "session",
            "quick-settings",
            "settings",
            "reload",
            "lock",
            "volume-up",
            "volume-down",
            "volume-mute",
            "mic-mute",
            "brightness-up",
            "brightness-down",
            "brightness-dim",
            "brightness-restore",
            "monitor-cycle",
        ] {
            assert_eq!(crate::validate_words(&[command]), Ok(()));
            assert!(
                startup_action(&arguments(&[command])).is_some(),
                "{command} has no action"
            );
        }
    }

    fn arguments(words: &[&str]) -> Vec<std::ffi::OsString> {
        std::iter::once(std::ffi::OsString::from("nosh"))
            .chain(words.iter().map(std::ffi::OsString::from))
            .collect()
    }
}
