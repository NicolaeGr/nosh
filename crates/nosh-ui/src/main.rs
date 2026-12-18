mod app;
mod auth_request;
mod bar;
mod center_panel;
mod indicator;
mod lock_screen;
mod menu;
mod notifications;
mod polkit_prompt;
mod power_menu;
mod quick_settings;
mod settings;

use std::process::ExitCode;

use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("nosh=info")),
        )
        .init();

    let arguments: Vec<std::ffi::OsString> = std::env::args_os().collect();

    if let Err(message) = validate_arguments(&arguments) {
        eprintln!("nosh: {message}");
        return ExitCode::FAILURE;
    }

    match app::run(arguments) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("nosh: {error}");
            ExitCode::FAILURE
        }
    }
}

/// The words after the program name, from the command on: flags before the
/// command are skipped, as are arguments that are not UTF-8.
fn command_words(arguments: &[std::ffi::OsString]) -> Vec<&str> {
    let words: Vec<&str> = arguments
        .iter()
        .skip(1)
        .filter_map(|argument| argument.to_str())
        .collect();
    let first = words
        .iter()
        .position(|word| !word.starts_with('-'))
        .unwrap_or(words.len());
    words[first..].to_vec()
}

/// Checks the command line before anything starts, so a mistake is reported
/// by the process that made it, with a failing exit status, and an unknown
/// word does not start a whole shell. `app::cli` maps the same words to
/// actions and relies on this check.
fn validate_arguments(arguments: &[std::ffi::OsString]) -> Result<(), String> {
    validate_words(&command_words(arguments))
}

fn validate_words(words: &[&str]) -> Result<(), String> {
    let Some((command, rest)) = words.split_first() else {
        // No command starts the shell.
        return Ok(());
    };
    match *command {
        "menu" => match rest.first() {
            Some(id) if !id.is_empty() => Ok(()),
            _ => Err("menu needs an id: nosh menu <id>".to_string()),
        },
        "session" | "quick-settings" | "settings" | "reload" | "lock" | "volume-up"
        | "volume-down" | "volume-mute" | "mic-mute" | "brightness-up" | "brightness-down" => {
            Ok(())
        }
        "brightness-dim" | "brightness-restore" => match rest.first() {
            Some(reason) if nosh_core::DimReason::parse(reason).is_none() => Err(format!(
                "unknown dim reason: {reason} (expected idle, lock, sleep or manual)"
            )),
            _ => Ok(()),
        },
        "monitor-cycle" => match rest.get(1) {
            Some(mode) if nosh_core::LayoutPreset::parse(mode).is_none() => Err(format!(
                "unknown layout mode: {mode} (expected extend, mirror, single or panning)"
            )),
            _ => Ok(()),
        },
        other => Err(format!("unknown command: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(words: &[&str]) -> Vec<std::ffi::OsString> {
        std::iter::once("nosh")
            .chain(words.iter().copied())
            .map(std::ffi::OsString::from)
            .collect()
    }

    #[test]
    fn no_command_starts_the_shell() {
        assert_eq!(validate_arguments(&arguments(&[])), Ok(()));
        assert_eq!(validate_arguments(&arguments(&["--verbose"])), Ok(()));
    }

    #[test]
    fn an_unknown_command_is_an_error() {
        assert!(validate_arguments(&arguments(&["power-profile"])).is_err());
        assert!(validate_arguments(&arguments(&["-v", "nonsense"])).is_err());
    }

    #[test]
    fn menu_needs_an_id() {
        assert!(validate_arguments(&arguments(&["menu"])).is_err());
        assert!(validate_arguments(&arguments(&["menu", ""])).is_err());
        assert_eq!(validate_arguments(&arguments(&["menu", "apps"])), Ok(()));
    }

    #[test]
    fn a_bad_dim_reason_is_an_error() {
        assert!(validate_arguments(&arguments(&["brightness-dim", "nap"])).is_err());
        assert!(validate_arguments(&arguments(&["brightness-restore", "nap"])).is_err());
        assert_eq!(
            validate_arguments(&arguments(&["brightness-dim", "lock"])),
            Ok(())
        );
        assert_eq!(
            validate_arguments(&arguments(&["brightness-restore"])),
            Ok(())
        );
    }

    #[test]
    fn a_bad_layout_mode_is_an_error() {
        assert!(validate_arguments(&arguments(&["monitor-cycle", "DP-2", "sideways"])).is_err());
        assert_eq!(
            validate_arguments(&arguments(&["monitor-cycle", "DP-2", "mirror"])),
            Ok(())
        );
        assert_eq!(validate_arguments(&arguments(&["monitor-cycle"])), Ok(()));
    }
}
