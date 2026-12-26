use std::collections::HashMap;
use std::fmt;
use std::path::Path;

use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, Visitor};
use zbus::{OwnedVariant, Signature, Variant};

use crate::notifications::image::{cache_image, RawImageData};
use crate::notifications::model::{
    HINT_ACTION_ICONS, HINT_ICON_DATA, HINT_IMAGE_DATA, HINT_IMAGE_DATA_LEGACY, HINT_IMAGE_PATH,
    HINT_IMAGE_PATH_LEGACY, HINT_RESIDENT, HINT_TRANSIENT, HINT_URGENCY,
};
use crate::properties::{PropertyValue, SmallProperty};

/// The hints of one `Notify` call, read into concrete types.
///
/// zbus' dynamic `OwnedVariant` turns every byte of an image payload into its
/// own variant, so a large image would allocate tens of megabytes before it is
/// cached. This type reads the image structure directly and skips hints the
/// store would drop anyway.
#[derive(Debug, Default)]
pub struct NotificationHints {
    image_data: Option<RawImageData>,
    image_data_legacy: Option<RawImageData>,
    icon_data: Option<RawImageData>,
    image_path: Option<String>,
    image_path_legacy: Option<String>,
    stored: HashMap<String, OwnedVariant>,
}

impl NotificationHints {
    /// Replaces raw image hints with a cached `image-path`, in the order the
    /// specification ranks them: `image-data`, a given path, then `icon_data`.
    /// Returns only the hints the store keeps.
    pub fn normalize(
        self,
        app_icon_present: bool,
        cache_dir: Option<&Path>,
    ) -> HashMap<String, OwnedVariant> {
        let NotificationHints {
            image_data,
            image_data_legacy,
            icon_data,
            image_path,
            image_path_legacy,
            mut stored,
        } = self;

        let mut path = if cache_dir.is_some() {
            image_path.or(image_path_legacy)
        } else {
            image_path
        };

        let selected = match image_data.or(image_data_legacy) {
            Some(raw) => Some(raw),
            None if path.is_some() => None,
            None if !app_icon_present => icon_data,
            None => None,
        };
        if let (Some(raw), Some(cache_dir)) = (selected, cache_dir) {
            match cache_image(raw, cache_dir) {
                Ok(Some(cached)) => {
                    path = Some(cached.to_string_lossy().into_owned());
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::debug!(%error, "dropping an unsupported notification image");
                }
            }
        }

        if let Some(path) = path {
            if let Ok(value) = OwnedVariant::try_from(Variant::from(path)) {
                stored.insert(HINT_IMAGE_PATH.to_string(), value);
            }
        }
        stored
    }

    #[cfg(test)]
    pub(crate) fn from_stored(stored: HashMap<String, OwnedVariant>) -> Self {
        Self {
            stored,
            ..Self::default()
        }
    }
}

impl zbus::Type for NotificationHints {
    const SIGNATURE: &'static Signature = <HashMap<String, OwnedVariant>>::SIGNATURE;
}

impl<'de> Deserialize<'de> for NotificationHints {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct HintsVisitor;

        impl<'de> Visitor<'de> for HintsVisitor {
            type Value = NotificationHints;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a notification hint map")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut hints = NotificationHints::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        HINT_IMAGE_DATA => {
                            hints.image_data = map.next_value::<PropertyValue<RawImageData>>()?.0
                        }
                        HINT_IMAGE_DATA_LEGACY => {
                            hints.image_data_legacy =
                                map.next_value::<PropertyValue<RawImageData>>()?.0
                        }
                        HINT_ICON_DATA => {
                            hints.icon_data = map.next_value::<PropertyValue<RawImageData>>()?.0
                        }
                        HINT_IMAGE_PATH => {
                            hints.image_path = map.next_value::<PropertyValue<String>>()?.0
                        }
                        HINT_IMAGE_PATH_LEGACY => {
                            hints.image_path_legacy = map.next_value::<PropertyValue<String>>()?.0
                        }
                        HINT_ACTION_ICONS | HINT_RESIDENT | HINT_TRANSIENT | HINT_URGENCY => {
                            if let Some(value) = map.next_value::<SmallProperty>()?.0 {
                                hints.stored.insert(key, value);
                            }
                        }
                        _ => {
                            let _: IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(hints)
            }
        }

        deserializer.deserialize_map(HintsVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value<T: Into<Variant<'static>>>(value: T) -> OwnedVariant {
        OwnedVariant::try_from(value.into()).unwrap()
    }

    fn hints(entries: &[(&str, OwnedVariant)]) -> NotificationHints {
        use zbus::wire::{serialized::Context, to_bytes, LE};

        let map: HashMap<String, OwnedVariant> = entries
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect();
        let bytes = to_bytes(Context::new(LE, 0), &map).unwrap();
        let (hints, _): (NotificationHints, usize) = bytes.deserialize().unwrap();
        hints
    }

    fn image_value(
        width: i32,
        height: i32,
        rowstride: i32,
        bits: i32,
        channels: i32,
        data: Vec<u8>,
    ) -> OwnedVariant {
        value((
            width,
            height,
            rowstride,
            channels == 4,
            bits,
            channels,
            data,
        ))
    }

    fn path_of(hints: &HashMap<String, OwnedVariant>) -> Option<String> {
        hints
            .get(HINT_IMAGE_PATH)
            .and_then(|value| String::try_from(value.clone()).ok())
    }

    #[test]
    fn rgb_data_becomes_a_cached_png() {
        let directory = tempfile::tempdir().unwrap();
        let normalized = hints(&[(
            HINT_IMAGE_DATA,
            image_value(2, 2, 6, 8, 3, vec![255; 2 * 6]),
        )])
        .normalize(false, Some(directory.path()));

        let path = path_of(&normalized).unwrap();
        assert!(Path::new(&path).exists());
        assert_eq!(normalized.len(), 1);
    }

    #[test]
    fn rows_with_padding_are_unpadded() {
        let directory = tempfile::tempdir().unwrap();
        let normalized = hints(&[(HINT_IMAGE_DATA, image_value(2, 2, 8, 8, 3, vec![0; 2 * 8]))])
            .normalize(false, Some(directory.path()));

        assert!(path_of(&normalized).is_some());
    }

    #[test]
    fn icon_data_is_used_only_without_a_path() {
        let directory = tempfile::tempdir().unwrap();
        let icon = || image_value(1, 1, 3, 8, 3, vec![1, 2, 3]);

        let normalized =
            hints(&[(HINT_ICON_DATA, icon())]).normalize(false, Some(directory.path()));
        assert!(path_of(&normalized).is_some());

        let normalized = hints(&[
            (HINT_ICON_DATA, icon()),
            (HINT_IMAGE_PATH_LEGACY, value("/given.png")),
        ])
        .normalize(false, Some(directory.path()));
        assert_eq!(path_of(&normalized).as_deref(), Some("/given.png"));
    }

    #[test]
    fn a_given_path_wins_over_icon_data() {
        let directory = tempfile::tempdir().unwrap();
        let normalized = hints(&[
            (HINT_ICON_DATA, image_value(1, 1, 3, 8, 3, vec![1, 2, 3])),
            (HINT_IMAGE_PATH, value("/given.png")),
        ])
        .normalize(false, Some(directory.path()));

        assert_eq!(path_of(&normalized).as_deref(), Some("/given.png"));
    }

    #[test]
    fn an_app_icon_wins_over_icon_data() {
        let directory = tempfile::tempdir().unwrap();
        let normalized = hints(&[(HINT_ICON_DATA, image_value(1, 1, 3, 8, 3, vec![1, 2, 3]))])
            .normalize(true, Some(directory.path()));

        assert!(path_of(&normalized).is_none());
    }

    #[test]
    fn rgba_data_is_accepted() {
        let directory = tempfile::tempdir().unwrap();
        let normalized = hints(&[(
            HINT_IMAGE_DATA,
            image_value(1, 1, 4, 8, 4, vec![1, 2, 3, 4]),
        )])
        .normalize(false, Some(directory.path()));

        assert!(path_of(&normalized).is_some());
    }

    #[test]
    fn unsupported_formats_are_dropped() {
        let directory = tempfile::tempdir().unwrap();

        for (bits, channels) in [(16, 3), (8, 2), (8, 5)] {
            let normalized = hints(&[(
                HINT_IMAGE_DATA,
                image_value(1, 1, 3, bits, channels, vec![0; 8]),
            )])
            .normalize(false, Some(directory.path()));

            assert!(path_of(&normalized).is_none());
            assert!(normalized.is_empty());
        }
    }

    #[test]
    fn short_or_oversized_images_are_rejected() {
        let directory = tempfile::tempdir().unwrap();

        let normalized = hints(&[(HINT_IMAGE_DATA, image_value(10, 10, 30, 8, 3, vec![0; 10]))])
            .normalize(false, Some(directory.path()));
        assert!(path_of(&normalized).is_none());

        let normalized = hints(&[(HINT_IMAGE_DATA, image_value(4097, 1, 3, 8, 3, vec![0; 3]))])
            .normalize(false, Some(directory.path()));
        assert!(path_of(&normalized).is_none());
    }

    #[test]
    fn malformed_image_hints_are_dropped() {
        let directory = tempfile::tempdir().unwrap();
        let normalized = hints(&[
            (HINT_IMAGE_DATA, value(1u8)),
            (HINT_ICON_DATA, value(2u8)),
            (HINT_RESIDENT, value(true)),
        ])
        .normalize(false, Some(directory.path()));

        assert_eq!(normalized.len(), 1);
        assert!(normalized.contains_key(HINT_RESIDENT));
    }

    #[test]
    fn unknown_hints_are_dropped() {
        let directory = tempfile::tempdir().unwrap();
        let normalized = hints(&[("unknown-flag", value(true)), (HINT_URGENCY, value(2u8))])
            .normalize(false, Some(directory.path()));

        assert_eq!(normalized.len(), 1);
        assert!(normalized.contains_key(HINT_URGENCY));
    }

    #[test]
    fn an_integer_urgency_is_kept() {
        let normalized = hints(&[(HINT_URGENCY, value(2i32))]).normalize(false, None);

        assert_eq!(
            crate::notifications::model::hint_u8(&normalized, HINT_URGENCY),
            Some(2)
        );
    }

    #[test]
    fn without_a_cache_directory_only_the_path_is_kept() {
        let normalized = hints(&[
            (HINT_IMAGE_DATA, image_value(1, 1, 3, 8, 3, vec![1, 2, 3])),
            (HINT_IMAGE_PATH_LEGACY, value("/legacy.png")),
            (HINT_IMAGE_PATH, value("/modern.png")),
        ])
        .normalize(false, None);

        assert_eq!(path_of(&normalized).as_deref(), Some("/modern.png"));
        assert_eq!(normalized.len(), 1);
    }
}
