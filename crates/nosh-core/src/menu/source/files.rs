use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use serde::Deserialize;

use super::{MenuSource, SourceEnv, SourceError};
use crate::menu::model::{MenuIcon, MenuItem, MenuPreview, MenuValue};
use crate::menu::query::SearchIndex;

const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp", "gif", "avif", "bmp"];

const MAX_DEPTH: usize = 32;
const MAX_ITEMS: usize = 50_000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FilesOptions {
    path: String,
    #[serde(default)]
    extensions: Vec<String>,
    #[serde(default)]
    recursive: bool,
    #[serde(default)]
    hidden: bool,
}

pub struct FilesSource {
    shared: Arc<Shared>,
}

/// Shared with the blocking thread that walks the tree. A source search is
/// aborted by the next keystroke, but the walk runs on and fills the cache.
struct Shared {
    scan: Scan,
    cache: Mutex<Option<Arc<SearchIndex>>>,
    walking: Mutex<()>,
    /// Bumped by `reset`, so a walk that started before it is not cached.
    epoch: AtomicU64,
}

struct Scan {
    root: PathBuf,
    extensions: Vec<String>,
    recursive: bool,
    hidden: bool,
}

impl FilesSource {
    pub fn from_options(
        options: Option<&toml::Value>,
        env: Arc<SourceEnv>,
    ) -> Result<Self, SourceError> {
        let Some(value) = options else {
            return Err(SourceError::Options {
                builtin: "files".to_string(),
                message: "missing options with a path".to_string(),
            });
        };
        let options: FilesOptions =
            value
                .clone()
                .try_into()
                .map_err(|error: toml::de::Error| SourceError::Options {
                    builtin: "files".to_string(),
                    message: error.to_string(),
                })?;

        if options.path.trim().is_empty() {
            return Err(SourceError::Options {
                builtin: "files".to_string(),
                message: "path is empty".to_string(),
            });
        }

        let scan = Scan {
            root: expand_tilde(&options.path, &env.home),
            extensions: options
                .extensions
                .into_iter()
                .map(|extension| {
                    extension
                        .trim()
                        .trim_start_matches('.')
                        .to_ascii_lowercase()
                })
                .filter(|extension| !extension.is_empty())
                .collect(),
            recursive: options.recursive,
            hidden: options.hidden,
        };
        Ok(Self {
            shared: Arc::new(Shared {
                scan,
                cache: Mutex::new(None),
                walking: Mutex::new(()),
                epoch: AtomicU64::new(0),
            }),
        })
    }

    async fn items(&self) -> Result<Arc<SearchIndex>, SourceError> {
        if let Some(items) = lock(&self.shared.cache).clone() {
            return Ok(items);
        }
        let shared = Arc::clone(&self.shared);
        tokio::task::spawn_blocking(move || shared.load())
            .await
            .map_err(|error| SourceError::Io {
                path: self.shared.scan.root.display().to_string(),
                message: error.to_string(),
            })?
    }
}

impl Shared {
    fn load(&self) -> Result<Arc<SearchIndex>, SourceError> {
        let _walking = lock(&self.walking);
        if let Some(items) = lock(&self.cache).clone() {
            return Ok(items);
        }
        let epoch = self.epoch.load(Ordering::Acquire);
        let items = Arc::new(SearchIndex::new(self.scan.run()?));
        let mut cache = lock(&self.cache);
        if self.epoch.load(Ordering::Acquire) == epoch {
            *cache = Some(Arc::clone(&items));
        }
        Ok(items)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Scan {
    fn run(&self) -> Result<Vec<MenuItem>, SourceError> {
        use std::os::unix::fs::MetadataExt;

        let root_metadata = std::fs::metadata(&self.root).map_err(|error| SourceError::Io {
            path: self.root.display().to_string(),
            message: error.to_string(),
        })?;
        let mut visited = std::collections::HashSet::new();
        visited.insert((root_metadata.dev(), root_metadata.ino()));

        let mut items = Vec::new();
        let mut stack = vec![(self.root.clone(), 0usize)];
        let mut first = true;

        'walk: while let Some((directory, depth)) = stack.pop() {
            let entries = match std::fs::read_dir(&directory) {
                Ok(entries) => entries,
                Err(error) if first => {
                    return Err(SourceError::Io {
                        path: directory.display().to_string(),
                        message: error.to_string(),
                    });
                }
                Err(_) => continue,
            };
            first = false;

            for entry in entries {
                let Ok(entry) = entry else {
                    continue;
                };

                let file_name = entry.file_name().to_string_lossy().to_string();
                if !self.hidden && file_name.starts_with('.') {
                    continue;
                }

                let path = entry.path();
                // `metadata` follows symlinks, so a linked wallpaper or
                // folder counts as what it points at. A dangling link fails
                // and is skipped.
                let Ok(metadata) = std::fs::metadata(&path) else {
                    continue;
                };

                if metadata.is_dir() {
                    if self.recursive
                        && depth < MAX_DEPTH
                        && visited.insert((metadata.dev(), metadata.ino()))
                    {
                        stack.push((path, depth + 1));
                    }
                    continue;
                }
                if !metadata.is_file() {
                    continue;
                }

                let extension = path
                    .extension()
                    .and_then(|value| value.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if !self.extensions.is_empty() && !self.extensions.contains(&extension) {
                    continue;
                }

                if let Some(item) = self.item_for(&path, &extension, Some(metadata)) {
                    items.push(item);
                    if items.len() >= MAX_ITEMS {
                        tracing::warn!(
                            path = %self.root.display(),
                            limit = MAX_ITEMS,
                            "the files source stopped at its item limit"
                        );
                        break 'walk;
                    }
                }
            }
        }

        items.sort_by_cached_key(|item| (item.name.to_lowercase(), item.id.clone()));
        Ok(items)
    }

    fn item_for(
        &self,
        path: &Path,
        extension: &str,
        metadata: Option<std::fs::Metadata>,
    ) -> Option<MenuItem> {
        let name = path
            .file_stem()
            .or_else(|| path.file_name())
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_string();
        if name.is_empty() {
            return None;
        }

        let mut item = MenuItem::new(path.display().to_string(), name.clone());
        item.description = path
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|value| value.to_str())
            .map(ToString::to_string);

        if IMAGE_EXTENSIONS.contains(&extension) {
            item.preview = Some(MenuPreview::Image {
                image: path.to_path_buf(),
            });
        } else {
            item.icon = Some(MenuIcon::Named("text-x-generic".to_string()));
        }

        item.fields.insert(
            "path".to_string(),
            MenuValue::String(path.display().to_string()),
        );
        item.fields
            .insert("name".to_string(), MenuValue::String(name));
        if let Some(directory) = path.parent() {
            item.fields.insert(
                "dir".to_string(),
                MenuValue::String(directory.display().to_string()),
            );
        }
        item.fields.insert(
            "extension".to_string(),
            MenuValue::String(extension.to_string()),
        );
        if let Some(metadata) = metadata {
            item.fields
                .insert("size".to_string(), MenuValue::Number(metadata.len() as f64));
        }

        Some(item)
    }
}

#[async_trait]
impl MenuSource for FilesSource {
    async fn query(&self, query: &str) -> Result<Vec<MenuItem>, SourceError> {
        Ok(self.items().await?.search(query, usize::MAX))
    }

    async fn shared_index(&self) -> Result<Option<Arc<SearchIndex>>, SourceError> {
        Ok(Some(self.items().await?))
    }

    async fn query_limited(&self, query: &str, limit: usize) -> Result<Vec<MenuItem>, SourceError> {
        Ok(self.items().await?.search(query, limit))
    }

    fn reset(&self) {
        let mut cache = lock(&self.shared.cache);
        self.shared.epoch.fetch_add(1, Ordering::AcqRel);
        *cache = None;
    }
}

fn expand_tilde(path: &str, home: &Path) -> PathBuf {
    if path == "~" {
        return home.to_path_buf();
    }
    match path.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(text: &str) -> toml::Value {
        toml::from_str(text).unwrap()
    }

    fn env(home: &Path) -> Arc<SourceEnv> {
        Arc::new(SourceEnv {
            home: home.to_path_buf(),
            config_dir: home.join(".config/nosh"),
            data_dirs: vec![home.join(".local/share")],
            menus: Arc::new(std::collections::BTreeMap::new()),
            usage: Arc::new(crate::menu::usage::Usage::empty()),
        })
    }

    #[tokio::test]
    async fn lists_and_filters_files() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("a.png"), b"x").unwrap();
        std::fs::write(directory.path().join("b.txt"), b"x").unwrap();
        std::fs::write(directory.path().join(".hidden.png"), b"x").unwrap();

        let source = FilesSource::from_options(
            Some(&options(&format!(
                "path = {:?}\nextensions = [\"png\"]",
                directory.path()
            ))),
            env(directory.path()),
        )
        .unwrap();

        let items = source.query("").await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "a");
        assert_eq!(
            items[0].preview,
            Some(MenuPreview::Image {
                image: directory.path().join("a.png"),
            })
        );
        assert_eq!(items[0].field("extension").as_deref(), Some("png"));
    }

    #[tokio::test]
    async fn recursion_is_optional() {
        let directory = tempfile::tempdir().unwrap();
        let nested = directory.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join("deep.png"), b"x").unwrap();

        let flat = FilesSource::from_options(
            Some(&options(&format!("path = {:?}", directory.path()))),
            env(directory.path()),
        )
        .unwrap();
        assert!(flat.query("").await.unwrap().is_empty());

        let recursive = FilesSource::from_options(
            Some(&options(&format!(
                "path = {:?}\nrecursive = true",
                directory.path()
            ))),
            env(directory.path()),
        )
        .unwrap();
        assert_eq!(recursive.query("").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn missing_directory_is_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let source = FilesSource::from_options(
            Some(&options(&format!(
                "path = {:?}",
                directory.path().join("missing")
            ))),
            env(directory.path()),
        )
        .unwrap();

        assert!(matches!(
            source.query("").await.unwrap_err(),
            SourceError::Io { .. }
        ));
    }

    #[tokio::test]
    async fn symlinked_files_and_folders_are_followed_once() {
        let directory = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::write(elsewhere.path().join("linked.png"), b"x").unwrap();
        std::os::unix::fs::symlink(
            elsewhere.path().join("linked.png"),
            directory.path().join("wall.png"),
        )
        .unwrap();
        let nested = directory.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join("deep.png"), b"x").unwrap();
        // A loop back to the root must not be walked again.
        std::os::unix::fs::symlink(directory.path(), nested.join("loop")).unwrap();
        std::os::unix::fs::symlink(
            directory.path().join("gone.png"),
            directory.path().join("dangling.png"),
        )
        .unwrap();

        let source = FilesSource::from_options(
            Some(&options(&format!(
                "path = {:?}\nrecursive = true",
                directory.path()
            ))),
            env(directory.path()),
        )
        .unwrap();
        let mut names: Vec<String> = source
            .query("")
            .await
            .unwrap()
            .into_iter()
            .map(|item| item.name)
            .collect();
        names.sort();
        assert_eq!(names, vec!["deep", "wall"]);
    }

    #[tokio::test]
    async fn the_shared_index_is_reused_and_a_query_can_be_limited() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("a.png"), b"x").unwrap();
        std::fs::write(directory.path().join("b.png"), b"x").unwrap();
        let source = FilesSource::from_options(
            Some(&options(&format!("path = {:?}", directory.path()))),
            env(directory.path()),
        )
        .unwrap();

        let first = source.shared_index().await.unwrap().unwrap();
        let second = source.shared_index().await.unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(source.query_limited("", 1).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_scan_is_kept_until_a_reset() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("a.png"), b"x").unwrap();
        let source = FilesSource::from_options(
            Some(&options(&format!("path = {:?}", directory.path()))),
            env(directory.path()),
        )
        .unwrap();
        assert_eq!(source.query("").await.unwrap().len(), 1);

        std::fs::write(directory.path().join("b.png"), b"x").unwrap();
        assert_eq!(source.query("").await.unwrap().len(), 1);

        source.reset();
        assert_eq!(source.query("").await.unwrap().len(), 2);
    }

    #[test]
    fn expands_the_home_prefix() {
        assert_eq!(
            expand_tilde("~/Pictures", Path::new("/home/user")),
            PathBuf::from("/home/user/Pictures")
        );
        assert_eq!(
            expand_tilde("/tmp/x", Path::new("/home/user")),
            PathBuf::from("/tmp/x")
        );
    }

    #[test]
    fn missing_path_option_is_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let error =
            FilesSource::from_options(Some(&options("recursive = true")), env(directory.path()));
        assert!(matches!(error, Err(SourceError::Options { .. })));
    }
}
