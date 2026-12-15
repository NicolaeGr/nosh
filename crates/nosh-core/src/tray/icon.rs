//! Pixmap decoding and icon theme path lookup.
//!
//! StatusNotifierItem pixmaps are ARGB32 in network byte order. The UI needs
//! RGBA bytes, so the core converts them once. Icon theme paths supplied by an
//! item are searched to a bounded depth and the result is cached.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::tray::model::IconPixmap;

/// The largest accepted pixmap side. A larger value is rejected instead of
/// allocating from an untrusted size.
pub const MAX_PIXMAP_SIZE: u32 = 512;

/// The pixmap side the bar wants. The bar draws icons at about 1em, so this
/// covers that at a scale of three or four.
pub const PIXMAP_TARGET_SIZE: u32 = 64;

/// The most pixels a pixmap may have to be scaled down. A larger one is
/// rejected, so one item cannot make every read expensive.
pub const MAX_SCALED_PIXELS: u64 = 2048 * 2048;

/// The largest depth searched below an item's icon theme path.
pub const MAX_ICON_DEPTH: usize = 4;

/// The largest number of lookups kept in an [`IconCache`].
pub const MAX_ICON_CACHE_ENTRIES: usize = 4096;

/// Decodes one `(width, height, bytes)` pixmap.
///
/// Rejects a side of zero or a side above [`MAX_PIXMAP_SIZE`], a short buffer,
/// and a size that overflows `usize`.
pub fn decode_argb32(width: i32, height: i32, bytes: &[u8]) -> Option<IconPixmap> {
    if width <= 0 || height <= 0 {
        return None;
    }

    let width = u32::try_from(width).ok()?;
    let height = u32::try_from(height).ok()?;
    if width > MAX_PIXMAP_SIZE || height > MAX_PIXMAP_SIZE {
        return None;
    }

    let pixels = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?;
    let needed = pixels.checked_mul(4)?;
    if bytes.len() < needed {
        return None;
    }

    let mut rgba = Vec::with_capacity(needed);
    for pixel in bytes[..needed].chunks_exact(4) {
        // Network byte order ARGB32: alpha, red, green, blue.
        rgba.extend_from_slice(&[pixel[1], pixel[2], pixel[3], pixel[0]]);
    }

    Some(IconPixmap {
        width,
        height,
        rgba,
    })
}

/// Decodes every valid pixmap in the list and returns the largest by area.
pub fn largest_pixmap(pixmaps: &[(i32, i32, Vec<u8>)]) -> Option<IconPixmap> {
    pixmaps
        .iter()
        .filter_map(|(width, height, bytes)| decode_argb32(*width, *height, bytes))
        .max_by_key(|pixmap| u64::from(pixmap.width) * u64::from(pixmap.height))
}

/// Picks the pixmap to show at `target` pixels and decodes it.
///
/// The smallest pixmap that is at least `target` on its longer side wins, so
/// the UI does not copy a large one it will scale down anyway. Without one,
/// the largest wins. A pixmap larger than `target` is scaled down to it,
/// which also keeps one above [`MAX_PIXMAP_SIZE`] instead of dropping it.
pub fn pick_pixmap(pixmaps: &[(i32, i32, Vec<u8>)], target: u32) -> Option<IconPixmap> {
    let target = target.max(1);
    let mut fit: Option<(u32, u32, &[u8])> = None;
    let mut largest: Option<(u32, u32, &[u8])> = None;
    let area = |(width, height, _): (u32, u32, &[u8])| u64::from(width) * u64::from(height);

    for (width, height, bytes) in pixmaps {
        let Some(candidate) = checked_pixmap(*width, *height, bytes) else {
            continue;
        };
        if candidate.0.max(candidate.1) >= target
            && fit.is_none_or(|fit| area(candidate) < area(fit))
        {
            fit = Some(candidate);
        }
        if largest.is_none_or(|largest| area(candidate) > area(largest)) {
            largest = Some(candidate);
        }
    }

    let (width, height, bytes) = fit.or(largest)?;
    if width.max(height) > target {
        Some(scale_down(width, height, bytes, target))
    } else {
        decode_argb32(width as i32, height as i32, bytes)
    }
}

/// Checks a pixmap's size against its buffer without decoding it.
fn checked_pixmap(width: i32, height: i32, bytes: &[u8]) -> Option<(u32, u32, &[u8])> {
    let width = u32::try_from(width).ok().filter(|side| *side > 0)?;
    let height = u32::try_from(height).ok().filter(|side| *side > 0)?;
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_SCALED_PIXELS {
        return None;
    }
    let needed = usize::try_from(pixels).ok()?.checked_mul(4)?;
    (bytes.len() >= needed).then(|| (width, height, &bytes[..needed]))
}

/// Scales an ARGB32 pixmap down so its longer side is `target`, averaging
/// each block of source pixels by alpha, and returns RGBA.
fn scale_down(width: u32, height: u32, bytes: &[u8], target: u32) -> IconPixmap {
    let longer = width.max(height);
    let scaled =
        |side: u32| ((u64::from(side) * u64::from(target)) / u64::from(longer)).max(1) as u32;
    let (out_width, out_height) = (scaled(width), scaled(height));
    let (source_width, source_height) = (width as usize, height as usize);
    let span = |index: u32, out: u32, source: usize| {
        let start = index as usize * source / out as usize;
        let end = ((index as usize + 1) * source / out as usize).max(start + 1);
        start..end.min(source)
    };

    let mut rgba = Vec::with_capacity(out_width as usize * out_height as usize * 4);
    for out_y in 0..out_height {
        let rows = span(out_y, out_height, source_height);
        for out_x in 0..out_width {
            let columns = span(out_x, out_width, source_width);
            let (mut alpha, mut red, mut green, mut blue, mut count) =
                (0u64, 0u64, 0u64, 0u64, 0u64);
            for y in rows.clone() {
                for x in columns.clone() {
                    let offset = (y * source_width + x) * 4;
                    let pixel = &bytes[offset..offset + 4];
                    let a = u64::from(pixel[0]);
                    alpha += a;
                    red += u64::from(pixel[1]) * a;
                    green += u64::from(pixel[2]) * a;
                    blue += u64::from(pixel[3]) * a;
                    count += 1;
                }
            }
            let channel = |sum: u64| sum.checked_div(alpha).unwrap_or(0) as u8;
            rgba.extend_from_slice(&[
                channel(red),
                channel(green),
                channel(blue),
                (alpha / count.max(1)) as u8,
            ]);
        }
    }

    IconPixmap {
        width: out_width,
        height: out_height,
        rgba,
    }
}

/// A cache of icon theme path lookups.
#[derive(Debug, Default)]
pub struct IconCache {
    entries: Mutex<HashMap<(PathBuf, String), Option<PathBuf>>>,
}

impl IconCache {
    /// Finds an icon file below `theme_path` and caches the result.
    ///
    /// The lookup does not follow directory symlinks, so it cannot loop. The
    /// depth and the number of visited entries are bounded.
    pub fn find(&self, theme_path: &Path, name: &str) -> Option<PathBuf> {
        let key = (theme_path.to_path_buf(), name.to_string());
        if let Ok(entries) = self.entries.lock() {
            if let Some(cached) = entries.get(&key) {
                return cached.clone();
            }
        }

        let found = find_icon_file(theme_path, name);
        if let Ok(mut entries) = self.entries.lock() {
            if entries.len() < MAX_ICON_CACHE_ENTRIES || entries.contains_key(&key) {
                entries.insert(key, found.clone());
            }
        }
        found
    }
}

/// The uncached lookup used by [`IconCache`]. Exposed for tests.
pub fn find_icon_file(theme_path: &Path, name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains('\0') {
        return None;
    }

    let direct = Path::new(name);
    if direct.is_absolute() && direct.is_file() {
        return Some(direct.to_path_buf());
    }

    let mut candidates = vec![name.to_string()];
    if Path::new(name).extension().is_none() {
        for extension in ["png", "svg", "xpm"] {
            candidates.push(format!("{name}.{extension}"));
        }
    }

    let mut visited = 0usize;
    search(theme_path, &candidates, 0, &mut visited)
}

fn search(
    directory: &Path,
    names: &[String],
    depth: usize,
    visited: &mut usize,
) -> Option<PathBuf> {
    if depth > MAX_ICON_DEPTH || *visited > 4096 {
        return None;
    }

    let entries = fs::read_dir(directory).ok()?;
    let mut directories = Vec::new();

    for entry in entries.flatten() {
        *visited += 1;
        if *visited > 4096 {
            return None;
        }

        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };
        let path = entry.path();

        if file_type.is_file() || (file_type.is_symlink() && path.is_file()) {
            let file_name = entry.file_name();
            let Some(file_name) = file_name.to_str() else {
                continue;
            };
            if names.iter().any(|name| name == file_name) {
                return Some(path);
            }
        } else if file_type.is_dir() {
            directories.push(path);
        }
    }

    // Sort for a stable result when an item ships several sizes.
    directories.sort();
    for directory in directories {
        if let Some(found) = search(&directory, names, depth + 1, visited) {
            return Some(found);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn argb_pixels_become_rgba() {
        let pixmap = decode_argb32(1, 1, &[0x80, 0x10, 0x20, 0x30]).unwrap();
        assert_eq!(pixmap.width, 1);
        assert_eq!(pixmap.height, 1);
        assert_eq!(pixmap.rgba, vec![0x10, 0x20, 0x30, 0x80]);
    }

    #[test]
    fn every_pixel_is_rotated() {
        let pixmap = decode_argb32(2, 1, &[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        assert_eq!(pixmap.rgba, vec![2, 3, 4, 1, 6, 7, 8, 5]);
    }

    #[test]
    fn zero_sized_pixmaps_are_rejected() {
        assert_eq!(decode_argb32(0, 1, &[]), None);
        assert_eq!(decode_argb32(1, 0, &[]), None);
        assert_eq!(decode_argb32(-1, -1, &[]), None);
    }

    #[test]
    fn oversized_pixmaps_are_rejected_without_allocating() {
        assert_eq!(decode_argb32(MAX_PIXMAP_SIZE as i32 + 1, 1, &[]), None);
        assert_eq!(decode_argb32(1, MAX_PIXMAP_SIZE as i32 + 1, &[]), None);
    }

    #[test]
    fn a_short_buffer_is_rejected() {
        assert_eq!(decode_argb32(2, 2, &[0; 15]), None);
        assert!(decode_argb32(2, 2, &[0; 16]).is_some());
    }

    #[test]
    fn the_largest_pixmap_wins() {
        let small = (1, 1, vec![0; 4]);
        let large = (2, 2, vec![0; 16]);
        let broken = (0, 4, vec![0; 16]);

        let chosen = largest_pixmap(&[small, broken, large]).unwrap();
        assert_eq!(chosen.width, 2);
        assert_eq!(chosen.height, 2);
    }

    #[test]
    fn the_smallest_pixmap_that_fits_wins() {
        let small = (16, 16, vec![0; 16 * 16 * 4]);
        let fits = (32, 32, vec![0; 32 * 32 * 4]);
        let large = (64, 64, vec![0; 64 * 64 * 4]);

        let chosen = pick_pixmap(&[large, small.clone(), fits], 32).unwrap();
        assert_eq!((chosen.width, chosen.height), (32, 32));

        // Nothing is large enough, so the largest wins.
        let chosen = pick_pixmap(&[small, (8, 8, vec![0; 8 * 8 * 4])], 32).unwrap();
        assert_eq!((chosen.width, chosen.height), (16, 16));
    }

    #[test]
    fn a_pixmap_above_the_size_limit_is_scaled_down() {
        let side = MAX_PIXMAP_SIZE as i32 * 2;
        let mut bytes = Vec::new();
        for _ in 0..side * side {
            bytes.extend_from_slice(&[0xff, 0x10, 0x20, 0x30]);
        }

        let chosen = pick_pixmap(&[(side, side, bytes)], 64).unwrap();
        assert_eq!((chosen.width, chosen.height), (64, 64));
        assert_eq!(chosen.rgba.len(), 64 * 64 * 4);
        assert_eq!(&chosen.rgba[..4], &[0x10, 0x20, 0x30, 0xff]);
    }

    #[test]
    fn scaling_keeps_the_aspect_ratio_and_weights_by_alpha() {
        // Two pixels side by side: opaque red and fully transparent green.
        let bytes = [0xff, 0xff, 0, 0, 0x00, 0, 0xff, 0];
        let chosen = pick_pixmap(&[(2, 1, bytes.to_vec())], 1).unwrap();
        assert_eq!((chosen.width, chosen.height), (1, 1));
        // The transparent pixel adds no colour, only half the coverage.
        assert_eq!(chosen.rgba, vec![0xff, 0, 0, 0x7f]);
    }

    #[test]
    fn no_valid_pixmap_means_none() {
        assert_eq!(pick_pixmap(&[], 32), None);
        assert_eq!(pick_pixmap(&[(0, 0, Vec::new())], 32), None);
        assert_eq!(pick_pixmap(&[(2, 2, vec![0; 15])], 32), None);
        assert_eq!(largest_pixmap(&[]), None);
        assert_eq!(largest_pixmap(&[(0, 0, Vec::new())]), None);
    }

    #[test]
    fn a_themed_name_is_found_below_the_theme_path() {
        let directory = tempfile::tempdir().unwrap();
        let icons = directory.path().join("icons").join("hicolor");
        fs::create_dir_all(&icons).unwrap();
        let file = icons.join("app.svg");
        fs::write(&file, b"<svg/>").unwrap();

        assert_eq!(find_icon_file(directory.path(), "app"), Some(file));
    }

    #[test]
    fn a_name_with_an_extension_is_found() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("app.png");
        fs::write(&file, b"png").unwrap();

        assert_eq!(
            find_icon_file(directory.path(), "app.png"),
            Some(file.clone())
        );
        assert_eq!(find_icon_file(directory.path(), "app"), Some(file));
    }

    #[test]
    fn a_lookup_stops_at_the_depth_limit() {
        let directory = tempfile::tempdir().unwrap();
        let mut deep = directory.path().join("1");
        for index in 2..=MAX_ICON_DEPTH + 2 {
            deep = deep.join(index.to_string());
        }
        fs::create_dir_all(&deep).unwrap();
        let file = deep.join("app.svg");
        fs::write(&file, b"<svg/>").unwrap();

        assert_eq!(find_icon_file(directory.path(), "app"), None);
    }

    #[test]
    fn a_missing_icon_is_cached_as_none() {
        let directory = tempfile::tempdir().unwrap();
        let cache = IconCache::default();

        assert_eq!(cache.find(directory.path(), "missing"), None);
        assert_eq!(cache.find(directory.path(), "missing"), None);
        assert_eq!(
            cache
                .entries
                .lock()
                .unwrap()
                .get(&(directory.path().to_path_buf(), "missing".to_string())),
            Some(&None)
        );
    }

    #[test]
    fn an_absolute_icon_name_is_used_directly() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("app.png");
        fs::write(&file, b"png").unwrap();

        assert_eq!(
            find_icon_file(directory.path(), file.to_str().unwrap()),
            Some(file)
        );
    }
}
