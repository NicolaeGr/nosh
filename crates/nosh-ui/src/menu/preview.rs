//! Item images, decoded off the main thread at the size they are shown.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};

use gtk::gdk;
use gtk::gdk_pixbuf::Pixbuf;
use gtk4 as gtk;

/// How many decoded images one open menu keeps.
const CACHE_LEN: usize = 256;

/// An image file and the size in device pixels it is decoded to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PreviewKey {
    pub path: PathBuf,
    pub width: i32,
    pub height: i32,
}

/// The decoded images of one open menu. The oldest one leaves first.
#[derive(Default)]
pub struct PreviewCache {
    textures: RefCell<HashMap<PreviewKey, gdk::Texture>>,
    order: RefCell<VecDeque<PreviewKey>>,
}

impl PreviewCache {
    pub fn get(&self, key: &PreviewKey) -> Option<gdk::Texture> {
        self.textures.borrow().get(key).cloned()
    }

    pub fn insert(&self, key: PreviewKey, texture: gdk::Texture) {
        let mut textures = self.textures.borrow_mut();
        if textures.insert(key.clone(), texture).is_some() {
            return;
        }
        let mut order = self.order.borrow_mut();
        order.push_back(key);
        if order.len() > CACHE_LEN {
            if let Some(oldest) = order.pop_front() {
                textures.remove(&oldest);
            }
        }
    }
}

/// Decodes an image so it covers `width` by `height`, and cuts off what lies
/// outside. A smaller image keeps its size. It blocks, so call it on a worker
/// thread.
pub fn decode(key: &PreviewKey) -> Option<gdk::Texture> {
    let pixbuf = match load_covering(&key.path, key.width, key.height) {
        Ok(pixbuf) => pixbuf,
        Err(error) => {
            tracing::debug!(%error, path = %key.path.display(), "cannot decode a menu image");
            return None;
        }
    };
    Some(gdk::Texture::for_pixbuf(&pixbuf))
}

fn load_covering(path: &Path, width: i32, height: i32) -> Result<Pixbuf, gtk::glib::Error> {
    let Some((_, source_width, source_height)) = Pixbuf::file_info(path) else {
        // The header is not readable, so let the full decode name the error.
        return Pixbuf::from_file(path);
    };
    let (scaled_width, scaled_height) = cover_size((source_width, source_height), (width, height));
    let pixbuf = Pixbuf::from_file_at_scale(path, scaled_width, scaled_height, false)?;

    let (full_width, full_height) = (pixbuf.width(), pixbuf.height());
    let (width, height) = (width.min(full_width), height.min(full_height));
    Ok(pixbuf.new_subpixbuf(
        (full_width - width) / 2,
        (full_height - height) / 2,
        width,
        height,
    ))
}

/// The size that covers `target` with the aspect ratio of `source`, without
/// enlarging it.
fn cover_size(source: (i32, i32), target: (i32, i32)) -> (i32, i32) {
    let (width, height) = (f64::from(source.0.max(1)), f64::from(source.1.max(1)));
    let scale = (f64::from(target.0) / width)
        .max(f64::from(target.1) / height)
        .min(1.0);
    (
        ((width * scale).round() as i32).max(1),
        ((height * scale).round() as i32).max(1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_image_shrinks_until_it_just_covers_the_target() {
        assert_eq!(cover_size((3840, 2160), (180, 110)), (196, 110));
        assert_eq!(cover_size((1000, 4000), (200, 110)), (200, 800));
    }

    #[test]
    fn a_small_image_keeps_its_size() {
        assert_eq!(cover_size((48, 48), (180, 110)), (48, 48));
        assert_eq!(cover_size((4000, 16), (36, 36)), (4000, 16));
    }

    #[test]
    fn a_decoded_image_is_cut_to_the_target() {
        let directory = std::env::temp_dir().join(format!("nosh-preview-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("wide.png");
        let source = Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, false, 8, 400, 100).unwrap();
        source.fill(0x336699ff);
        source.savev(&path, "png", &[]).unwrap();

        let pixbuf = load_covering(&path, 50, 50).unwrap();
        std::fs::remove_dir_all(&directory).unwrap();
        assert_eq!((pixbuf.width(), pixbuf.height()), (50, 50));
    }
}
