use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::de::{self, Deserialize, Deserializer, SeqAccess, Visitor};
use sha2::{Digest, Sha256};
use zbus::{OwnedVariant, Signature};

pub const MAX_DIMENSION: u32 = 4096;
pub const MAX_RAW_BYTES: usize = 32 * 1024 * 1024;
/// An unreferenced image this new is kept, because the notification it belongs
/// to may not be in the store yet.
const PRUNE_AGE: Duration = Duration::from_secs(300);

type RawImageTuple = (i32, i32, i32, bool, i32, i32, Vec<u8>);

#[derive(Debug)]
pub struct RawImageData {
    pub width: i32,
    pub height: i32,
    pub rowstride: i32,
    pub has_alpha: bool,
    pub bits_per_sample: i32,
    pub channels: i32,
    pub data: Vec<u8>,
}

impl zbus::Type for RawImageData {
    const SIGNATURE: &'static Signature = RawImageTuple::SIGNATURE;
}

impl<'de> Deserialize<'de> for RawImageData {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ImageVisitor;

        impl<'de> Visitor<'de> for ImageVisitor {
            type Value = RawImageData;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a notification image structure")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let width: i32 = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(0, &self))?;
                let height: i32 = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(1, &self))?;
                let rowstride: i32 = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(2, &self))?;
                let has_alpha: bool = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(3, &self))?;
                let bits_per_sample: i32 = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(4, &self))?;
                let channels: i32 = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(5, &self))?;
                let data: ImageBytes = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(6, &self))?;
                Ok(RawImageData {
                    width,
                    height,
                    rowstride,
                    has_alpha,
                    bits_per_sample,
                    channels,
                    data: data.0,
                })
            }
        }

        deserializer.deserialize_tuple(7, ImageVisitor)
    }
}

struct ImageBytes(Vec<u8>);

impl<'de> Deserialize<'de> for ImageBytes {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct BytesVisitor;

        impl<'de> Visitor<'de> for BytesVisitor {
            type Value = ImageBytes;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a byte array")
            }

            fn visit_bytes<E>(self, bytes: &[u8]) -> Result<Self::Value, E> {
                Ok(ImageBytes(bytes.to_vec()))
            }

            fn visit_byte_buf<E>(self, bytes: Vec<u8>) -> Result<Self::Value, E> {
                Ok(ImageBytes(bytes))
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut bytes = Vec::new();
                while let Some(byte) = seq.next_element::<u8>()? {
                    bytes.push(byte);
                }
                Ok(ImageBytes(bytes))
            }
        }

        deserializer.deserialize_byte_buf(BytesVisitor)
    }
}

impl TryFrom<OwnedVariant> for RawImageData {
    type Error = String;

    fn try_from(value: OwnedVariant) -> Result<Self, Self::Error> {
        let (width, height, rowstride, has_alpha, bits_per_sample, channels, data) =
            RawImageTuple::try_from(value).map_err(|error| error.to_string())?;
        Ok(RawImageData {
            width,
            height,
            rowstride,
            has_alpha,
            bits_per_sample,
            channels,
            data,
        })
    }
}

pub fn cache_image_value(
    value: &OwnedVariant,
    cache_dir: &Path,
) -> Result<Option<PathBuf>, String> {
    let value = value.try_clone().map_err(|error| error.to_string())?;
    let raw = RawImageData::try_from(value)?;
    cache_image(raw, cache_dir)
}

pub fn cache_image(raw: RawImageData, cache_dir: &Path) -> Result<Option<PathBuf>, String> {
    let RawImageData {
        width,
        height,
        rowstride,
        has_alpha: _,
        bits_per_sample,
        channels,
        data,
    } = raw;

    if width <= 0 || height <= 0 {
        return Err("the image has no area".to_string());
    }
    let width = width as u32;
    let height = height as u32;
    if width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(format!("the image is larger than {MAX_DIMENSION} pixels"));
    }
    if bits_per_sample != 8 {
        return Err(format!("unsupported bit depth {bits_per_sample}"));
    }
    if channels != 3 && channels != 4 {
        return Err(format!("unsupported channel count {channels}"));
    }
    let channels = channels as usize;
    let row_bytes = width as usize * channels;
    let stride = if rowstride <= 0 {
        row_bytes
    } else {
        rowstride as usize
    };
    if stride < row_bytes {
        return Err("the row stride is smaller than one row".to_string());
    }
    // The last row may come without its padding.
    let expected = stride
        .checked_mul(height as usize - 1)
        .and_then(|bytes| bytes.checked_add(row_bytes))
        .ok_or_else(|| "the image dimensions overflow".to_string())?;
    if data.len() < expected {
        return Err("the image data is shorter than its dimensions".to_string());
    }
    if data.len() > MAX_RAW_BYTES {
        return Err("the image data is too large".to_string());
    }

    let pixels: std::borrow::Cow<'_, [u8]> = if stride == row_bytes {
        std::borrow::Cow::Borrowed(&data[..row_bytes * height as usize])
    } else {
        let mut pixels = Vec::with_capacity(row_bytes * height as usize);
        for row in 0..height as usize {
            let start = row * stride;
            pixels.extend_from_slice(&data[start..start + row_bytes]);
        }
        std::borrow::Cow::Owned(pixels)
    };

    let png = encode_png(width, height, channels, &pixels)?;
    let digest = Sha256::digest(&png);
    let hash = format!("{digest:x}");
    let path = cache_dir.join(format!("{hash}.png"));

    if path.exists() {
        // Marks the file as fresh, so `prune_cache` does not take it before
        // the new notification is stored.
        let touched = std::fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(SystemTime::now()));
        if let Err(error) = touched {
            tracing::debug!(%error, "a cached notification image could not be touched");
        }
        return Ok(Some(path));
    }

    std::fs::create_dir_all(cache_dir).map_err(|error| error.to_string())?;
    let tmp = cache_dir.join(format!(".{hash}.png.tmp"));
    std::fs::write(&tmp, &png).map_err(|error| error.to_string())?;
    if let Err(error) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error.to_string());
    }

    Ok(Some(path))
}

pub fn prune_cache(cache_dir: &Path, used: &HashSet<PathBuf>) {
    prune_older_than(cache_dir, used, PRUNE_AGE);
}

fn prune_older_than(cache_dir: &Path, used: &HashSet<PathBuf>, age: Duration) {
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let ours = name.ends_with(".png") || name.ends_with(".png.tmp");
        if !ours || used.contains(&path) {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| modified.elapsed().is_ok_and(|elapsed| elapsed >= age));
        if old {
            if let Err(error) = std::fs::remove_file(&path) {
                tracing::debug!(%error, "an unused notification image could not be removed");
            }
        }
    }
}

fn encode_png(width: u32, height: u32, channels: usize, pixels: &[u8]) -> Result<Vec<u8>, String> {
    let mut encoded = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut encoded, width, height);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_color(if channels == 4 {
            png::ColorType::Rgba
        } else {
            png::ColorType::Rgb
        });
        let mut writer = encoder.write_header().map_err(|error| error.to_string())?;
        writer
            .write_image_data(pixels)
            .map_err(|error| error.to_string())?;
    }
    Ok(encoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::Variant;

    fn image_value(
        width: i32,
        height: i32,
        rowstride: i32,
        bits: i32,
        channels: i32,
        data: Vec<u8>,
    ) -> OwnedVariant {
        let structure: (i32, i32, i32, bool, i32, i32, Vec<u8>) = (
            width,
            height,
            rowstride,
            channels == 4,
            bits,
            channels,
            data,
        );
        OwnedVariant::try_from(Variant::from(structure)).unwrap()
    }

    #[test]
    fn raw_image_data_decodes_from_the_wire() {
        use zbus::wire::{serialized::Context, to_bytes, LE};

        let structure: RawImageTuple = (2, 2, 6, false, 8, 3, vec![255; 2 * 6]);
        let bytes = to_bytes(Context::new(LE, 0), &structure).unwrap();
        let (raw, _): (RawImageData, usize) = bytes.deserialize().unwrap();
        assert_eq!(raw.width, 2);
        assert_eq!(raw.height, 2);
        assert_eq!(raw.data.len(), 12);

        let directory = tempfile::tempdir().unwrap();
        assert!(cache_image(raw, directory.path()).unwrap().is_some());
    }

    #[test]
    fn the_last_row_may_lack_its_padding() {
        let directory = tempfile::tempdir().unwrap();
        let value = image_value(2, 2, 8, 8, 3, vec![0; 8 + 6]);
        assert!(cache_image_value(&value, directory.path())
            .unwrap()
            .is_some());

        let value = image_value(2, 2, 8, 8, 3, vec![0; 8 + 5]);
        assert!(cache_image_value(&value, directory.path()).is_err());
    }

    #[test]
    fn pruning_keeps_used_and_new_images() {
        let directory = tempfile::tempdir().unwrap();
        let cache = |pixel: u8| {
            cache_image_value(
                &image_value(1, 1, 3, 8, 3, vec![pixel; 3]),
                directory.path(),
            )
            .unwrap()
            .unwrap()
        };
        let (used, unused) = (cache(1), cache(2));
        let keep = HashSet::from([used.clone()]);

        prune_cache(directory.path(), &keep);
        assert!(unused.exists());

        prune_older_than(directory.path(), &keep, Duration::ZERO);
        assert!(used.exists());
        assert!(!unused.exists());
    }

    #[test]
    fn identical_images_share_a_file() {
        let directory = tempfile::tempdir().unwrap();
        let value = || image_value(1, 1, 3, 8, 3, vec![10, 20, 30]);

        let first = cache_image_value(&value(), directory.path()).unwrap();
        let second = cache_image_value(&value(), directory.path()).unwrap();

        assert_eq!(first, second);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}
