use std::collections::HashMap;
use std::path::PathBuf;

use zbus::OwnedVariant;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TrayStatus {
    #[default]
    Passive,
    Active,
    NeedsAttention,
}

impl TrayStatus {
    pub fn parse(value: &str) -> Self {
        match value {
            "Active" => Self::Active,
            "NeedsAttention" => Self::NeedsAttention,
            _ => Self::Passive,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TrayCategory {
    #[default]
    ApplicationStatus,
    Communications,
    SystemServices,
    Hardware,
}

impl TrayCategory {
    pub fn parse(value: &str) -> Self {
        match value {
            "Communications" => Self::Communications,
            "SystemServices" => Self::SystemServices,
            "Hardware" => Self::Hardware,
            _ => Self::ApplicationStatus,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IconPixmap {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayIcon {
    File(PathBuf),
    Pixmap(IconPixmap),
    Named(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayItemModel {
    pub item_id: String,
    pub bus_name: String,
    pub object_path: String,
    pub id: String,
    pub title: String,
    pub status: TrayStatus,
    pub category: TrayCategory,
    pub tooltip_title: String,
    pub tooltip_description: String,
    pub icon_name: Option<String>,
    pub icon_theme_path: Option<PathBuf>,
    pub icon_pixmap: Option<IconPixmap>,
    pub icon_file: Option<PathBuf>,
    pub menu_path: Option<String>,
    pub is_menu: bool,
}

impl TrayItemModel {
    pub fn icon(&self) -> Option<TrayIcon> {
        if let Some(file) = &self.icon_file {
            return Some(TrayIcon::File(file.clone()));
        }
        if let Some(name) = self.icon_name.as_ref().filter(|name| !name.is_empty()) {
            return Some(TrayIcon::Named(name.clone()));
        }
        self.icon_pixmap.clone().map(TrayIcon::Pixmap)
    }

    pub fn tooltip_markup(&self) -> String {
        let title = escape_markup(&self.tooltip_title);
        let description = escape_markup(&self.tooltip_description);
        match (title.is_empty(), description.is_empty()) {
            (true, true) => String::new(),
            (true, false) => description,
            (false, true) => title,
            (false, false) => format!("{title}\n{description}"),
        }
    }
}

fn escape_markup(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TrayMenuItemKind {
    #[default]
    Standard,
    Separator,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayToggleType {
    Checkmark,
    Radio,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TrayToggleState {
    #[default]
    Off,
    On,
    Indeterminate,
}

impl TrayToggleState {
    pub fn from_raw(raw: i32) -> Self {
        match raw {
            1 => Self::On,
            2 => Self::Indeterminate,
            _ => Self::Off,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayMenuItem {
    pub id: i32,
    pub label: String,
    pub enabled: bool,
    pub visible: bool,
    pub kind: TrayMenuItemKind,
    pub toggle_type: Option<TrayToggleType>,
    pub toggle_state: TrayToggleState,
    pub icon_name: Option<String>,
    pub shortcut: Vec<String>,
    pub children: Vec<TrayMenuItem>,
}

impl TrayMenuItem {
    pub fn is_toggle(&self) -> bool {
        self.toggle_type.is_some()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrayMenu {
    pub revision: u32,
    pub items: Vec<TrayMenuItem>,
}

impl TrayMenu {
    pub fn find(&self, id: i32) -> Option<&TrayMenuItem> {
        find_item(&self.items, id)
    }

    pub fn find_mut(&mut self, id: i32) -> Option<&mut TrayMenuItem> {
        find_item_mut(&mut self.items, id)
    }

    pub fn apply_updates(&mut self, updates: &[(i32, HashMap<String, OwnedVariant>)]) -> bool {
        let mut changed = false;
        for (id, properties) in updates {
            if let Some(item) = self.find_mut(*id) {
                changed |= apply_properties(item, properties);
            }
        }
        changed
    }

    pub fn apply_removed(&mut self, removals: &[(i32, Vec<String>)]) -> bool {
        let mut changed = false;
        for (id, properties) in removals {
            if let Some(item) = self.find_mut(*id) {
                changed |= remove_properties(item, properties);
            }
        }
        changed
    }
}

fn find_item(items: &[TrayMenuItem], id: i32) -> Option<&TrayMenuItem> {
    for item in items {
        if item.id == id {
            return Some(item);
        }
        if let Some(found) = find_item(&item.children, id) {
            return Some(found);
        }
    }
    None
}

fn find_item_mut(items: &mut [TrayMenuItem], id: i32) -> Option<&mut TrayMenuItem> {
    for item in items {
        if item.id == id {
            return Some(item);
        }
        if let Some(found) = find_item_mut(&mut item.children, id) {
            return Some(found);
        }
    }
    None
}

pub(crate) fn item_from_properties(
    id: i32,
    properties: &HashMap<String, OwnedVariant>,
    children: Vec<TrayMenuItem>,
) -> TrayMenuItem {
    let mut item = TrayMenuItem {
        id,
        label: String::new(),
        enabled: true,
        visible: true,
        kind: TrayMenuItemKind::Standard,
        toggle_type: None,
        toggle_state: TrayToggleState::Off,
        icon_name: None,
        shortcut: Vec::new(),
        children,
    };
    apply_properties(&mut item, properties);
    item
}

pub(crate) fn apply_properties(
    item: &mut TrayMenuItem,
    properties: &HashMap<String, OwnedVariant>,
) -> bool {
    let mut changed = false;

    if let Some(label) = get_string(properties, "label") {
        if item.label != label {
            item.label = label;
            changed = true;
        }
    }
    if let Some(enabled) = get_bool(properties, "enabled") {
        if item.enabled != enabled {
            item.enabled = enabled;
            changed = true;
        }
    }
    if let Some(visible) = get_bool(properties, "visible") {
        if item.visible != visible {
            item.visible = visible;
            changed = true;
        }
    }
    if let Some(kind) = get_string(properties, "type") {
        let kind = if kind == "separator" {
            TrayMenuItemKind::Separator
        } else {
            TrayMenuItemKind::Standard
        };
        if item.kind != kind {
            item.kind = kind;
            changed = true;
        }
    }
    if let Some(toggle) = get_string(properties, "toggle-type") {
        let toggle = match toggle.as_str() {
            "checkmark" => Some(TrayToggleType::Checkmark),
            "radio" => Some(TrayToggleType::Radio),
            _ => None,
        };
        if item.toggle_type != toggle {
            item.toggle_type = toggle;
            changed = true;
        }
    }
    if let Some(state) = get_i32(properties, "toggle-state") {
        let state = TrayToggleState::from_raw(state);
        if item.toggle_state != state {
            item.toggle_state = state;
            changed = true;
        }
    }
    if let Some(icon) = get_string(properties, "icon-name") {
        let icon = Some(icon).filter(|icon| !icon.is_empty());
        if item.icon_name != icon {
            item.icon_name = icon;
            changed = true;
        }
    }
    if let Some(shortcut) = get_strings(properties, "shortcut") {
        if item.shortcut != shortcut {
            item.shortcut = shortcut;
            changed = true;
        }
    }

    changed
}

fn get_string(values: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    get::<String>(values, key)
}

fn get_bool(values: &HashMap<String, OwnedVariant>, key: &str) -> Option<bool> {
    get::<bool>(values, key)
}

fn get_i32(values: &HashMap<String, OwnedVariant>, key: &str) -> Option<i32> {
    get::<i32>(values, key)
}

fn get_strings(values: &HashMap<String, OwnedVariant>, key: &str) -> Option<Vec<String>> {
    get::<Vec<String>>(values, key)
}

fn remove_properties(item: &mut TrayMenuItem, properties: &[String]) -> bool {
    let mut changed = false;

    for property in properties {
        match property.as_str() {
            "label" => {
                if !item.label.is_empty() {
                    item.label.clear();
                    changed = true;
                }
            }
            "enabled" => {
                if !item.enabled {
                    item.enabled = true;
                    changed = true;
                }
            }
            "visible" => {
                if !item.visible {
                    item.visible = true;
                    changed = true;
                }
            }
            "type" => {
                if item.kind != TrayMenuItemKind::Standard {
                    item.kind = TrayMenuItemKind::Standard;
                    changed = true;
                }
            }
            "toggle-type" => {
                if item.toggle_type.is_some() {
                    item.toggle_type = None;
                    changed = true;
                }
            }
            "toggle-state" => {
                if item.toggle_state != TrayToggleState::Off {
                    item.toggle_state = TrayToggleState::Off;
                    changed = true;
                }
            }
            "icon-name" => {
                if item.icon_name.take().is_some() {
                    changed = true;
                }
            }
            "shortcut" => {
                if !item.shortcut.is_empty() {
                    item.shortcut.clear();
                    changed = true;
                }
            }
            _ => {}
        }
    }

    changed
}

pub(crate) fn get<T>(values: &HashMap<String, OwnedVariant>, key: &str) -> Option<T>
where
    T: TryFrom<OwnedVariant>,
{
    let value = values.get(key)?.try_clone().ok()?;
    T::try_from(value).ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayCommand {
    Activate {
        item_id: String,
        x: i32,
        y: i32,
    },
    SecondaryActivate {
        item_id: String,
        x: i32,
        y: i32,
    },
    ContextMenu {
        item_id: String,
        x: i32,
        y: i32,
    },
    Scroll {
        item_id: String,
        delta: i32,
        horizontal: bool,
    },
    MenuAboutToShow {
        item_id: String,
    },
    MenuEvent {
        item_id: String,
        menu_id: i32,
        event: String,
    },
}

#[derive(Debug, Clone)]
pub enum TrayEvent {
    Snapshot(Vec<TrayItemModel>),
    ItemAdded {
        item: TrayItemModel,
        menu: Option<TrayMenu>,
    },
    ItemUpdated {
        item: TrayItemModel,
    },
    ItemRemoved {
        item_id: String,
    },
    MenuUpdated {
        item_id: String,
        menu: Option<TrayMenu>,
    },
    BackendChanged {
        backend: &'static str,
    },
    Unavailable,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item() -> TrayItemModel {
        TrayItemModel {
            item_id: ":1.2/StatusNotifierItem".to_string(),
            bus_name: ":1.2".to_string(),
            object_path: "/StatusNotifierItem".to_string(),
            id: "app".to_string(),
            title: "App".to_string(),
            status: TrayStatus::Active,
            category: TrayCategory::ApplicationStatus,
            tooltip_title: "App".to_string(),
            tooltip_description: "Running".to_string(),
            icon_name: Some("app-icon".to_string()),
            icon_theme_path: None,
            icon_pixmap: None,
            icon_file: None,
            menu_path: None,
            is_menu: false,
        }
    }

    #[test]
    fn status_and_category_parse_known_values_and_default_others() {
        assert_eq!(TrayStatus::parse("Active"), TrayStatus::Active);
        assert_eq!(
            TrayStatus::parse("NeedsAttention"),
            TrayStatus::NeedsAttention
        );
        assert_eq!(TrayStatus::parse("Passive"), TrayStatus::Passive);
        assert_eq!(TrayStatus::parse("unexpected"), TrayStatus::Passive);

        assert_eq!(
            TrayCategory::parse("Communications"),
            TrayCategory::Communications
        );
        assert_eq!(
            TrayCategory::parse("SystemServices"),
            TrayCategory::SystemServices
        );
        assert_eq!(TrayCategory::parse("Hardware"), TrayCategory::Hardware);
        assert_eq!(
            TrayCategory::parse("unexpected"),
            TrayCategory::ApplicationStatus
        );
    }

    #[test]
    fn the_icon_prefers_a_file_then_a_name_then_a_pixmap() {
        let mut model = item();
        model.icon_pixmap = Some(IconPixmap {
            width: 1,
            height: 1,
            rgba: vec![0, 0, 0, 255],
        });

        assert_eq!(model.icon(), Some(TrayIcon::Named("app-icon".to_string())));

        model.icon_file = Some(PathBuf::from("/tmp/icon.png"));
        assert_eq!(
            model.icon(),
            Some(TrayIcon::File(PathBuf::from("/tmp/icon.png")))
        );

        model.icon_file = None;
        model.icon_name = None;
        assert_eq!(
            model.icon(),
            Some(TrayIcon::Pixmap(IconPixmap {
                width: 1,
                height: 1,
                rgba: vec![0, 0, 0, 255],
            }))
        );
    }

    #[test]
    fn the_tooltip_joins_the_title_and_description() {
        let model = item();
        assert_eq!(model.tooltip_markup(), "App\nRunning");

        let mut model = item();
        model.tooltip_description.clear();
        assert_eq!(model.tooltip_markup(), "App");

        let mut model = item();
        model.tooltip_title.clear();
        assert_eq!(model.tooltip_markup(), "Running");

        let mut model = item();
        model.tooltip_title.clear();
        model.tooltip_description.clear();
        assert_eq!(model.tooltip_markup(), "");
    }

    #[test]
    fn the_tooltip_escapes_glib_markup() {
        let mut model = item();
        model.tooltip_title = "<b>a & b</b>".to_string();
        model.tooltip_description = "\"quoted\"".to_string();
        assert_eq!(
            model.tooltip_markup(),
            "&lt;b&gt;a &amp; b&lt;/b&gt;\n&quot;quoted&quot;"
        );
    }

    #[test]
    fn menu_items_are_found_at_any_depth() {
        let menu = TrayMenu {
            revision: 3,
            items: vec![TrayMenuItem {
                id: 1,
                label: "One".to_string(),
                enabled: true,
                visible: true,
                kind: TrayMenuItemKind::Standard,
                toggle_type: None,
                toggle_state: TrayToggleState::Off,
                icon_name: None,
                shortcut: Vec::new(),
                children: vec![TrayMenuItem {
                    id: 2,
                    label: "Two".to_string(),
                    enabled: true,
                    visible: true,
                    kind: TrayMenuItemKind::Standard,
                    toggle_type: None,
                    toggle_state: TrayToggleState::Off,
                    icon_name: None,
                    shortcut: Vec::new(),
                    children: Vec::new(),
                }],
            }],
        };

        assert_eq!(menu.find(1).map(|item| item.label.as_str()), Some("One"));
        assert_eq!(menu.find(2).map(|item| item.label.as_str()), Some("Two"));
        assert!(menu.find(3).is_none());
    }
}
