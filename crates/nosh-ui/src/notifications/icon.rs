//! The picture of a notification, for the popup and the centre panel.

use std::path::{Path, PathBuf};

use gtk::gdk;
use gtk::gdk_pixbuf::Pixbuf;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use nosh_core::Notification;

const FALLBACK_ICONS: [&str; 3] = [
    "preferences-system-notifications-symbolic",
    "notification-symbolic",
    "dialog-information-symbolic",
];

#[derive(Debug, PartialEq, Eq)]
enum Source {
    File(PathBuf),
    Name(String),
}

impl Source {
    /// Reads a hint that is a path, a `file://` URI, or an icon name.
    fn parse(value: &str) -> Option<Self> {
        if value.is_empty() {
            return None;
        }
        if value.starts_with("file://") {
            return gio::File::for_uri(value).path().map(Self::File);
        }
        if Path::new(value).is_absolute() {
            return Some(Self::File(PathBuf::from(value)));
        }
        // Any other URI is not something to fetch.
        (!value.contains('/')).then(|| Self::Name(value.to_string()))
    }
}

/// Builds the icon at `pixels` logical pixels. Files are decoded on a worker
/// thread and appear when they are ready. The second value is true when only
/// the generic icon was found.
pub(crate) fn notification_icon(notification: &Notification, pixels: i32) -> (gtk::Image, bool) {
    let image = gtk::Image::new();
    image.set_pixel_size(pixels);

    let hint = notification.image_path();
    let sources = [hint.as_deref(), Some(notification.app_icon.as_str())];
    let mut file = None;
    let mut name = None;
    for source in sources.into_iter().flatten().filter_map(Source::parse) {
        match source {
            Source::File(path) if file.is_none() && name.is_none() && path.is_file() => {
                file = Some(path);
            }
            Source::Name(wanted) if name.is_none() => name = themed(&wanted),
            _ => {}
        }
    }

    // The name also stands in while the file loads, or when it is broken.
    let fallback = file.is_none() && name.is_none();
    image.set_icon_name(Some(&name.unwrap_or_else(fallback_icon)));
    if let Some(path) = file {
        load(&image, path, pixels);
    }
    (image, fallback)
}

/// The icon name when the theme has it, also in another letter case.
pub(crate) fn themed(name: &str) -> Option<String> {
    let theme = gtk::IconTheme::for_display(&gdk::Display::default()?);
    [name.to_string(), name.to_lowercase(), name.to_uppercase()]
        .into_iter()
        .find(|candidate| theme.has_icon(candidate))
}

fn fallback_icon() -> String {
    FALLBACK_ICONS
        .into_iter()
        .find_map(themed)
        .unwrap_or_else(|| FALLBACK_ICONS[2].to_string())
}

fn load(image: &gtk::Image, path: PathBuf, pixels: i32) {
    // Twice the size stays sharp on a scaled monitor.
    let side = pixels * 2;
    let weak = image.downgrade();
    glib::spawn_future_local(async move {
        let decoded = gio::spawn_blocking(move || {
            Pixbuf::from_file_at_scale(&path, side, side, true)
                .map(|pixbuf| gdk::Texture::for_pixbuf(&pixbuf))
        })
        .await;
        let Some(image) = weak.upgrade() else {
            return;
        };
        match decoded {
            Ok(Ok(texture)) => image.set_paintable(Some(&texture)),
            Ok(Err(error)) => tracing::debug!(%error, "a notification image could not be decoded"),
            Err(_) => tracing::warn!("decoding a notification image panicked"),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_are_paths_uris_or_names() {
        let file = |path: &str| Some(Source::File(PathBuf::from(path)));
        assert_eq!(Source::parse("/a/b.png"), file("/a/b.png"));
        assert_eq!(Source::parse("file:///a/b%20c.png"), file("/a/b c.png"));
        assert_eq!(
            Source::parse("mail-unread"),
            Some(Source::Name("mail-unread".to_string()))
        );
        assert_eq!(Source::parse("https://x.test/a.png"), None);
        assert_eq!(Source::parse(""), None);
    }
}
