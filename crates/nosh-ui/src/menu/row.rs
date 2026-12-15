//! The widget of one menu item. The list view reuses it for many items.

use std::cell::{OnceCell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk::subclass::prelude::*;
use gtk4 as gtk;
use nosh_core::{ItemLayout, ItemState, MenuIcon, MenuItem, MenuPreview};

use super::preview::{decode, PreviewCache, PreviewKey};

/// The icon or image size of a row.
const ROW_MEDIA: i32 = 36;
/// The named icon size of a tile or card.
const TILE_ICON: i32 = 40;
/// The smallest image of a tile or card.
const TILE_MEDIA: (i32, i32) = (180, 110);

glib::wrapper! {
    pub struct MenuRow(ObjectSubclass<imp::MenuRow>)
        @extends gtk::Box, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Orientable;
}

/// The child widgets. Optional parts are hidden while an item lacks them.
struct Parts {
    layout: ItemLayout,
    cell_width: i32,
    previews: Rc<PreviewCache>,
    /// Shows named icons, and the images of a row.
    icon: gtk::Image,
    /// Shows the images of a tile or card, which fill the cell width.
    picture: Option<gtk::Picture>,
    title: gtk::Label,
    /// A tile has no description.
    description: Option<gtk::Label>,
    badge: gtk::Label,
}

/// A running image load. Dropping it stops the load, or skips the decode when
/// no thread has started it yet.
struct Loading {
    task: glib::JoinHandle<()>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for Loading {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.task.abort();
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct MenuRow {
        pub(super) parts: OnceCell<Parts>,
        pub(super) loading: RefCell<Option<Loading>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for MenuRow {
        const NAME: &'static str = "NoshMenuRow";
        type Type = super::MenuRow;
        type ParentType = gtk::Box;
    }

    impl ObjectImpl for MenuRow {}
    impl WidgetImpl for MenuRow {}
    impl BoxImpl for MenuRow {}
}

impl MenuRow {
    /// Builds the widgets for one cell. `cell_width` is the expected width, so
    /// tile images are decoded large enough to fill it.
    pub fn new(layout: ItemLayout, cell_width: i32, previews: Rc<PreviewCache>) -> Self {
        let root: Self = glib::Object::new();
        let row = layout == ItemLayout::Row;
        root.set_orientation(if row {
            gtk::Orientation::Horizontal
        } else {
            gtk::Orientation::Vertical
        });
        root.set_spacing(if row { 10 } else { 4 });
        root.add_css_class("MenuItem");
        root.add_css_class(match layout {
            ItemLayout::Row => "MenuItemRow",
            ItemLayout::Tile => "MenuItemTile",
            ItemLayout::Card => "MenuItemCard",
        });

        let icon_size = if row { ROW_MEDIA } else { TILE_ICON };
        let icon = gtk::Image::new();
        icon.set_pixel_size(icon_size);
        icon.set_size_request(icon_size, icon_size);
        icon.set_halign(gtk::Align::Center);
        icon.set_valign(gtk::Align::Center);
        icon.set_overflow(gtk::Overflow::Hidden);
        root.append(&icon);

        let picture = (!row).then(|| {
            let picture = gtk::Picture::new();
            picture.set_content_fit(gtk::ContentFit::Cover);
            picture.set_can_shrink(true);
            picture.set_size_request(TILE_MEDIA.0, TILE_MEDIA.1);
            picture.add_css_class("MenuItemMedia");
            root.append(&picture);
            picture
        });

        let title = label("MenuItemTitle");
        title.set_hexpand(true);
        title.set_xalign(0.0);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);

        let description = (layout != ItemLayout::Tile).then(|| {
            let description = label("MenuItemDescription");
            description.set_xalign(0.0);
            description.set_ellipsize(gtk::pango::EllipsizeMode::End);
            description
        });

        let badge = label("MenuItemBadge");
        badge.set_valign(gtk::Align::Center);

        if row {
            let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
            text.set_hexpand(true);
            text.set_valign(gtk::Align::Center);
            text.append(&title);
            if let Some(description) = &description {
                text.append(description);
            }
            root.append(&text);
        } else {
            root.set_size_request(160, -1);
            root.append(&title);
            if let Some(description) = &description {
                root.append(description);
            }
        }
        root.append(&badge);

        let parts = Parts {
            layout,
            cell_width,
            previews,
            icon,
            picture,
            title,
            description,
            badge,
        };
        if root.imp().parts.set(parts).is_err() {
            unreachable!("the row was just created");
        }
        root
    }

    /// Shows an item in place of the previous one.
    pub fn bind(&self, item: &MenuItem) {
        self.unbind();
        let parts = self.parts();

        parts.title.set_text(&item.name);
        if let Some(description) = &parts.description {
            set_optional_text(description, item.description.as_deref());
        }
        set_optional_text(&parts.badge, item.badge.as_deref());

        match &item.state {
            ItemState::Disabled { reason } => {
                self.add_css_class("MenuItemDisabled");
                self.set_tooltip_text(Some(reason));
            }
            _ => {
                self.remove_css_class("MenuItemDisabled");
                self.set_tooltip_text(None);
            }
        }

        match (&item.preview, &item.icon) {
            (Some(MenuPreview::Image { image }), _) | (None, Some(MenuIcon::Image { image })) => {
                self.show_image(image);
            }
            (None, Some(MenuIcon::Named(name))) => {
                parts.icon.set_icon_name(Some(&resolve_icon_name(name)));
                parts.icon.remove_css_class("MenuItemMedia");
                self.show_media(true, false);
            }
            (Some(MenuPreview::Text { .. }), _) | (None, None) => self.show_media(false, false),
        }
    }

    /// Stops the image load and lets go of the image.
    pub fn unbind(&self) {
        self.imp().loading.take();
        self.set_texture(None);
    }

    fn parts(&self) -> &Parts {
        self.imp()
            .parts
            .get()
            .expect("MenuRow::new sets the widgets")
    }

    fn show_media(&self, icon: bool, picture: bool) {
        let parts = self.parts();
        parts.icon.set_visible(icon);
        if let Some(widget) = &parts.picture {
            widget.set_visible(picture);
        }
    }

    fn set_texture(&self, texture: Option<&gdk::Texture>) {
        let parts = self.parts();
        match &parts.picture {
            Some(picture) => picture.set_paintable(texture),
            None => parts.icon.set_paintable(texture),
        }
    }

    fn show_image(&self, path: &Path) {
        let parts = self.parts();
        let row = parts.layout == ItemLayout::Row;
        if row {
            parts.icon.add_css_class("MenuItemMedia");
        }
        self.show_media(row, !row);

        let (width, height) = if row {
            (ROW_MEDIA, ROW_MEDIA)
        } else {
            (parts.cell_width.max(TILE_MEDIA.0), TILE_MEDIA.1)
        };
        let scale = self.scale_factor();
        let key = PreviewKey {
            path: path.to_path_buf(),
            width: width * scale,
            height: height * scale,
        };
        if let Some(texture) = parts.previews.get(&key) {
            self.set_texture(Some(&texture));
            return;
        }

        let cancelled = Arc::new(AtomicBool::new(false));
        let task = glib::spawn_future_local({
            let row = self.downgrade();
            let previews = Rc::clone(&parts.previews);
            let cancelled = Arc::clone(&cancelled);
            async move {
                let decoded = gio::spawn_blocking({
                    let key = key.clone();
                    move || {
                        if cancelled.load(Ordering::Relaxed) {
                            return None;
                        }
                        decode(&key)
                    }
                })
                .await;
                let Ok(Some(texture)) = decoded else {
                    return;
                };
                previews.insert(key, texture.clone());
                if let Some(row) = row.upgrade() {
                    row.set_texture(Some(&texture));
                }
            }
        });
        self.imp()
            .loading
            .replace(Some(Loading { task, cancelled }));
    }
}

fn label(class: &str) -> gtk::Label {
    let label = gtk::Label::new(None);
    label.add_css_class(class);
    label
}

fn set_optional_text(label: &gtk::Label, text: Option<&str>) {
    label.set_text(text.unwrap_or_default());
    label.set_visible(text.is_some());
}

/// GTK renders an unknown icon name as `image-missing`. Use a generic
/// executable icon instead when the theme has no entry for the name.
fn resolve_icon_name(name: &str) -> String {
    const FALLBACK: &str = "application-x-executable";
    let Some(display) = gdk::Display::default() else {
        return name.to_string();
    };
    let theme = gtk::IconTheme::for_display(&display);
    if theme.has_icon(name) {
        name.to_string()
    } else {
        FALLBACK.to_string()
    }
}
