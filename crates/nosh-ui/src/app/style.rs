//! The built-in and user stylesheets.

use std::cell::RefCell;

use gtk::gdk;
use gtk4 as gtk;

const STYLE: &str = include_str!("../../resources/style.css");
const MENU_STYLE: &str = include_str!("../../resources/menu.css");
const QUICK_SETTINGS_STYLE: &str = include_str!("../../resources/quick_settings.css");
const NOTIFICATIONS_STYLE: &str = include_str!("../../resources/notifications.css");
const CENTER_PANEL_STYLE: &str = include_str!("../../resources/center_panel.css");
const POWER_MENU_STYLE: &str = include_str!("../../resources/power_menu.css");
const LOCK_SCREEN_STYLE: &str = include_str!("../../resources/lock_screen.css");

thread_local! {
    static USER_STYLE_PROVIDER: RefCell<Option<gtk::CssProvider>> = const { RefCell::new(None) };
}

/// When this marker is present in the user stylesheet it is replaced with the
/// complete built-in stylesheet at load time.
const BUILTIN_MARKER: &str = "/* nosh:builtin-styles */";

const USER_STYLE_TEMPLATE: &str = "\
/*
 * User stylesheet for nosh.
 *
 * The marker below is replaced with the built-in stylesheet at startup, so
 * everything here can extend or override the shell without copying it. Add
 * your own rules after the marker. Remove the marker to stop including the
 * built-in rules in this file.
 */
/* nosh:builtin-styles */

/* Examples:
 *
 * .Bar {
 *   background: rgba(0, 0, 0, 0.55);
 * }
 *
 * .MenuItem {
 *   border-radius: 6px;
 * }
 */
";

pub(super) fn install_css() {
    let Some(display) = gdk::Display::default() else {
        return;
    };

    let builtin = builtin_style();
    add_css(&display, &builtin, gtk::STYLE_PROVIDER_PRIORITY_USER);

    let Ok(paths) = nosh_core::NoshPaths::from_env() else {
        return;
    };

    if let Err(error) = std::fs::create_dir_all(paths.menus_dir()) {
        tracing::warn!(
            %error,
            path = %paths.menus_dir().display(),
            "cannot create the menus directory"
        );
    }

    install_user_style(&display, &builtin);
}

fn builtin_style() -> String {
    format!(
        "{STYLE}\n{MENU_STYLE}\n{QUICK_SETTINGS_STYLE}\n{NOTIFICATIONS_STYLE}\n{CENTER_PANEL_STYLE}\n{POWER_MENU_STYLE}\n{LOCK_SCREEN_STYLE}"
    )
}

/// Loads or updates the user stylesheet. The provider is reused so a reload
/// replaces its rules instead of stacking another one.
fn install_user_style(display: &gdk::Display, builtin: &str) {
    let Ok(paths) = nosh_core::NoshPaths::from_env() else {
        return;
    };
    let path = paths.user_styles();
    ensure_user_style(&path);

    let css = match std::fs::read_to_string(&path) {
        Ok(text) => expand_user_style(&text, builtin),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            tracing::warn!(
                %error,
                path = %path.display(),
                "cannot read the user stylesheet"
            );
            return;
        }
    };

    USER_STYLE_PROVIDER.with(|slot| {
        let mut slot = slot.borrow_mut();
        match slot.as_ref() {
            Some(provider) => provider.load_from_data(&css),
            None => {
                let provider = make_css_provider(&css);
                gtk::style_context_add_provider_for_display(
                    display,
                    &provider,
                    gtk::STYLE_PROVIDER_PRIORITY_USER + 1,
                );
                *slot = Some(provider);
            }
        }
    });
}

/// Re-reads the user stylesheet so a change reaches the next invocation.
pub(super) fn refresh_user_style() {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let builtin = builtin_style();
    install_user_style(&display, &builtin);
}

fn ensure_user_style(path: &std::path::Path) {
    if path.exists() {
        return;
    }
    if let Some(parent) = path.parent() {
        if let Err(error) = std::fs::create_dir_all(parent) {
            tracing::warn!(%error, path = %parent.display(), "cannot create the config directory");
            return;
        }
    }
    match std::fs::write(path, USER_STYLE_TEMPLATE) {
        Ok(()) => tracing::info!(path = %path.display(), "wrote the user stylesheet template"),
        Err(error) => tracing::warn!(
            %error,
            path = %path.display(),
            "cannot write the user stylesheet template"
        ),
    }
}

fn add_css(display: &gdk::Display, css: &str, priority: u32) -> gtk::CssProvider {
    let provider = make_css_provider(css);
    gtk::style_context_add_provider_for_display(display, &provider, priority);
    provider
}

fn make_css_provider(css: &str) -> gtk::CssProvider {
    let provider = gtk::CssProvider::new();
    provider.connect_parsing_error(|_, section, error| {
        tracing::warn!(
            line = section.start_location().lines() + 1,
            %error,
            "CSS parse error"
        );
    });
    provider.load_from_data(css);
    provider
}

fn expand_user_style(text: &str, builtin: &str) -> String {
    text.replace(BUILTIN_MARKER, builtin)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_builtin_marker_is_replaced() {
        let text = "a\n/* nosh:builtin-styles */\nb";
        assert_eq!(expand_user_style(text, "BUILTIN"), "a\nBUILTIN\nb");
    }

    #[test]
    fn a_stylesheet_without_the_marker_is_unchanged() {
        let text = ".MenuItem { opacity: 0.5; }";
        assert_eq!(expand_user_style(text, "BUILTIN"), text);
    }
}
