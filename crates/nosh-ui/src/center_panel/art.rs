//! Cover art: finding, loading, and decoding it.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use gtk::gdk;
use gtk::prelude::*;
use gtk4 as gtk;
use nosh_core::MediaModel;

use super::MEDIA_WIDTH;

/// Cover art keeps its own aspect ratio inside this box. The width matches
/// the media page minus its horizontal padding.
const ART_MAX_WIDTH: i32 = MEDIA_WIDTH - 2 * 15;

const ART_MAX_HEIGHT: i32 = 168;

const ART_MIN_HEIGHT: i32 = 132;

/// Square placeholder when no player supplies art.
pub(super) const ART_SQUARE: i32 = 168;

/// The browser art fallback accepts files modified this close to the track
/// change, which covers the browser writing the image just before it reports
/// the new track.
const ART_STALE_TOLERANCE: Duration = Duration::from_secs(3);

/// Identifies the track, so a metadata update that drops the art URL still
/// reloads when the track changes.
pub(super) fn art_key(model: &MediaModel) -> String {
    format!(
        "{}\u{1f}{}\u{1f}{}\u{1f}{}",
        model.player.as_deref().unwrap_or_default(),
        model.title,
        model.artist,
        model.art_url
    )
}

pub(super) fn art_path(url: &str) -> Option<PathBuf> {
    gtk::gio::File::for_uri(url).path()
}

pub(super) fn is_remote_url(url: &str) -> bool {
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://")
}

/// Decoded cover art, scaled to the size the panel shows it at.
pub(super) struct LoadedArt {
    pub(super) texture: gdk::Texture,
    pub(super) width: i32,
    pub(super) height: i32,
}

/// Where a Firefox-family browser's art may be, for a track without a usable
/// art URL.
pub(super) struct BrowserArt {
    /// The artwork directory, when already known.
    pub(super) dir: Option<PathBuf>,
    /// Images older than this belong to an earlier track. `None` accepts any.
    pub(super) since: Option<SystemTime>,
}

/// Loads the art from a local file, then from the browser's artwork
/// directory. Runs on a worker thread. Also returns the browser directory it
/// found, so the next load does not search for it again.
pub(super) fn load_local_art(
    path: Option<PathBuf>,
    browser: Option<BrowserArt>,
) -> (Option<LoadedArt>, Option<PathBuf>) {
    if let Some(art) = path.and_then(|path| std::fs::read(path).ok()) {
        if let Some(art) = decode_art(&art) {
            return (Some(art), None);
        }
    }
    let Some(browser) = browser else {
        return (None, None);
    };
    let Some(dir) = browser.dir.or_else(find_browser_art_dir) else {
        return (None, None);
    };
    let art = newest_image(&dir)
        .filter(|(modified, _)| {
            browser
                .since
                .is_none_or(|started| *modified + ART_STALE_TOLERANCE >= started)
        })
        .and_then(|(_, file)| std::fs::read(file).ok())
        .and_then(|bytes| decode_art(&bytes));
    (art, Some(dir))
}

/// Decodes an image straight to the size the art box shows it at, so a large
/// cover is never held at full size.
pub(super) fn decode_art(bytes: &[u8]) -> Option<LoadedArt> {
    use gtk::gdk_pixbuf::prelude::*;

    let loader = gtk::gdk_pixbuf::PixbufLoader::new();
    loader.connect_size_prepared(|loader, width, height| {
        let (width, height) = art_size(width, height);
        loader.set_size(width, height);
    });
    let written = loader.write(bytes);
    // A loader must be closed even after a failed write.
    let closed = loader.close();
    written.ok()?;
    closed.ok()?;
    let pixbuf = loader.pixbuf()?;
    Some(LoadedArt {
        texture: gdk::Texture::for_pixbuf(&pixbuf),
        width: pixbuf.width(),
        height: pixbuf.height(),
    })
}

/// The browser art directory for the Firefox family. Each browser keeps its
/// profile root in a different place, but all of them write artwork into a
/// `firefox-mpris` directory under it.
fn find_browser_art_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let home = Path::new(&home);
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    let roots = [
        home.join(".zen"),
        home.join(".mozilla/firefox"),
        config.join("mozilla/firefox"),
        home.join(".librewolf"),
        home.join(".waterfox"),
        home.join(".floorp"),
    ];

    let mut best: Option<(SystemTime, PathBuf)> = None;
    for root in roots {
        let dir = root.join("firefox-mpris");
        let Some((modified, _)) = newest_image(&dir) else {
            continue;
        };
        if best.as_ref().is_none_or(|(time, _)| modified > *time) {
            best = Some((modified, dir));
        }
    }
    best.map(|(_, dir)| dir)
}

fn newest_image(dir: &Path) -> Option<(SystemTime, PathBuf)> {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        let is_image = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                matches!(
                    extension.to_ascii_lowercase().as_str(),
                    "png" | "jpg" | "jpeg" | "webp"
                )
            });
        if !is_image || !path.is_file() {
            continue;
        }
        let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified()) else {
            continue;
        };
        if best.as_ref().is_none_or(|(time, _)| modified > *time) {
            best = Some((modified, path));
        }
    }
    best
}

/// Fits the cover inside the art box without changing its aspect ratio.
fn art_size(width: i32, height: i32) -> (i32, i32) {
    if width <= 0 || height <= 0 {
        return (ART_SQUARE, ART_SQUARE);
    }
    let aspect = f64::from(width) / f64::from(height);
    let max_width = f64::from(ART_MAX_WIDTH);
    let max_height = f64::from(ART_MAX_HEIGHT);
    let (mut width, mut height) = if aspect >= max_width / max_height {
        (max_width, max_width / aspect)
    } else {
        (max_height * aspect, max_height)
    };
    if height < f64::from(ART_MIN_HEIGHT) {
        height = f64::from(ART_MIN_HEIGHT);
        width = (height * aspect).min(max_width);
    }
    (
        (width.round() as i32).max(1),
        (height.round() as i32).max(1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_art_urls_are_fetched() {
        assert!(is_remote_url("https://i.scdn.co/image/ab67"));
        assert!(is_remote_url("HTTP://example.org/a.png"));
        assert!(!is_remote_url("file:///tmp/art.png"));
        assert!(!is_remote_url(""));
        assert!(!is_remote_url("http"));
    }

    #[test]
    fn undecodable_art_is_rejected() {
        assert!(decode_art(b"not an image").is_none());
        assert!(decode_art(b"").is_none());
    }
}
