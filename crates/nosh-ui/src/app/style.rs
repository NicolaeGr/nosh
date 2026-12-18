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
const SETTINGS_STYLE: &str = include_str!("../../resources/settings.css");

thread_local! {
    static USER_STYLE: RefCell<Option<UserStyle>> = const { RefCell::new(None) };
}

/// The user stylesheet's provider and the text it holds.
struct UserStyle {
    provider: gtk::CssProvider,
    css: String,
}

const USER_STYLE_TEMPLATE: &str = "\
/*
 * User stylesheet for nosh.
 *
 * The built-in stylesheet is always loaded below this file, so everything
 * here extends or overrides the shell without copying it.
 */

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

    gtk::style_context_add_provider_for_display(
        &display,
        &css_provider(&builtin_style(), "built-in"),
        gtk::STYLE_PROVIDER_PRIORITY_USER,
    );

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

    refresh_user_style();
}

fn builtin_style() -> String {
    format!(
        "{STYLE}\n{MENU_STYLE}\n{QUICK_SETTINGS_STYLE}\n{NOTIFICATIONS_STYLE}\n{CENTER_PANEL_STYLE}\n{POWER_MENU_STYLE}\n{LOCK_SCREEN_STYLE}\n{SETTINGS_STYLE}"
    )
}

/// Re-reads the user stylesheet so a change reaches the next invocation. The
/// file is loaded as written, so a parse error names its own line. A reload
/// restyles every widget, so an unchanged file is left alone.
///
/// Older templates carry a `nosh:builtin-styles` marker. It is a plain CSS
/// comment here, because the built-in provider stays installed either way.
pub(super) fn refresh_user_style() {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let Ok(paths) = nosh_core::NoshPaths::from_env() else {
        return;
    };
    let path = paths.user_styles();
    ensure_user_style(&path);

    let css = match std::fs::read_to_string(&path) {
        Ok(css) => css,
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

    USER_STYLE.with_borrow_mut(|slot| match slot {
        Some(style) if style.css == css => {}
        Some(style) => {
            style.provider.load_from_data(&css);
            style.css = css;
        }
        None => {
            let provider = css_provider(&css, &path.display().to_string());
            gtk::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk::STYLE_PROVIDER_PRIORITY_USER + 1,
            );
            *slot = Some(UserStyle { provider, css });
        }
    });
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

/// Builds a provider whose parse errors name `file`.
pub(crate) fn css_provider(css: &str, file: &str) -> gtk::CssProvider {
    let provider = gtk::CssProvider::new();
    let file = file.to_string();
    provider.connect_parsing_error(move |_, section, error| {
        tracing::warn!(
            file,
            line = section.start_location().lines() + 1,
            %error,
            "CSS parse error"
        );
    });
    provider.load_from_data(css);
    provider
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_user_template_holds_only_comments() {
        let mut rest = USER_STYLE_TEMPLATE;
        let mut rules = String::new();
        while let Some((before, comment)) = rest.split_once("/*") {
            rules.push_str(before);
            rest = comment.split_once("*/").expect("a closed comment").1;
        }
        rules.push_str(rest);
        assert_eq!(rules.trim(), "");
    }

    #[test]
    fn every_surface_is_in_the_builtin_style() {
        let builtin = builtin_style();
        for class in [".Bar", ".MenuRoot", ".LockCard", ".PowerCard"] {
            assert!(builtin.contains(class), "{class} is missing");
        }
    }
}
