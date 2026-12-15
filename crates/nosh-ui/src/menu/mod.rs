//! One layer-shell window per open menu, with a virtualized item list.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use nosh_core::menu::model::{Anchor, Keyboard, Layer as CoreLayer};
use nosh_core::MenuCommand;
use nosh_core::{Core, MenuDef, MenuItem, MenuKey, ViewKind};

use crate::app::css_provider;

mod preview;
mod row;

use preview::PreviewCache;
use row::MenuRow;

pub struct MenuManager {
    windows: HashMap<String, MenuWindow>,
    styles: HashMap<String, MenuStyle>,
}

/// A per-menu stylesheet and the text its provider holds.
struct MenuStyle {
    provider: gtk::CssProvider,
    css: String,
}

impl MenuManager {
    pub fn new() -> Self {
        Self {
            windows: HashMap::new(),
            styles: HashMap::new(),
        }
    }

    pub fn open(&mut self, id: String, def: MenuDef, app: &gtk::Application, core: Rc<Core>) {
        self.close(&id);
        self.refresh_style(&id);
        let window = MenuWindow::new(app, &id, def, core);
        window.present();
        self.windows.insert(id, window);
    }

    /// Re-reads `menus.d/<id>.css` so a change reaches the next invocation.
    /// Rules should be scoped with `.menu-<id>` to avoid changing other menus.
    fn refresh_style(&mut self, id: &str) {
        let Ok(paths) = nosh_core::NoshPaths::from_env() else {
            return;
        };
        let path = paths.menus_dir().join(format!("{id}.css"));
        let css = match std::fs::read_to_string(&path) {
            Ok(css) => css,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(MenuStyle { provider, .. }) = self.styles.remove(id) {
                    if let Some(display) = gdk::Display::default() {
                        gtk::style_context_remove_provider_for_display(&display, &provider);
                    }
                }
                return;
            }
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "cannot read the per-menu stylesheet");
                return;
            }
        };

        if let Some(style) = self.styles.get_mut(id) {
            // A reload restyles every widget, so an unchanged file is left.
            if style.css != css {
                style.provider.load_from_data(&css);
                style.css = css;
            }
            return;
        }

        let Some(display) = gdk::Display::default() else {
            return;
        };
        let provider = css_provider(&css, &path.display().to_string());
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_USER + 2,
        );
        self.styles
            .insert(id.to_string(), MenuStyle { provider, css });
    }

    pub fn set_results(&mut self, id: &str, generation: u64, items: Vec<MenuItem>) {
        if let Some(window) = self.windows.get_mut(id) {
            window.set_results(generation, items);
        }
    }

    pub fn show_error(&mut self, id: &str, message: &str) {
        if let Some(window) = self.windows.get_mut(id) {
            window.show_error(message);
            window.activating.set(false);
        } else {
            // A menu that fails before it opens has no window to show it in.
            tracing::warn!(menu = id, message, "a menu without a window failed");
        }
    }

    /// Accepts the next activation after one that kept the menu open.
    pub fn finish_action(&mut self, id: &str) {
        if let Some(window) = self.windows.get(id) {
            window.activating.set(false);
        }
    }

    pub fn close(&mut self, id: &str) {
        if let Some(window) = self.windows.remove(id) {
            window.destroy();
        }
    }

    /// Destroys every open menu window and returns their ids, so the caller
    /// can end the matching core sessions.
    pub fn close_all(&mut self) -> Vec<String> {
        self.windows
            .drain()
            .map(|(id, window)| {
                window.destroy();
                id
            })
            .collect()
    }
}

struct MenuWindow {
    window: gtk::ApplicationWindow,
    store: gio::ListStore,
    selection: gtk::SingleSelection,
    entry: gtk::Entry,
    error: gtk::Label,
    /// The generation of the list in `store`, sent back with an activation
    /// so the core can tell which list an index belongs to.
    generation: Rc<Cell<u64>>,
    /// Set while the core answers an activation, so a repeated Enter or a
    /// second click does not launch the item again.
    activating: Rc<Cell<bool>>,
}

impl MenuWindow {
    fn new(app: &gtk::Application, id: &str, def: MenuDef, core: Rc<Core>) -> Self {
        // An exclusive menu holds the keyboard, so a click beside it has to
        // close it. Its surface covers the output to receive that click, like
        // the power menu, and the panel takes the configured place inside.
        let full_screen = def.window.keyboard == Keyboard::Exclusive;

        let window = gtk::ApplicationWindow::new(app);
        window.set_decorated(false);
        window.init_layer_shell();
        window.set_namespace(Some(&def.namespace(id)));
        window.set_layer(map_layer(def.window.layer));
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            window.set_anchor(edge, full_screen || is_anchored(&def, edge));
        }
        window.set_keyboard_mode(map_keyboard(def.window.keyboard));
        window.add_css_class("Menu");
        window.add_css_class(&format!("menu-{id}"));
        window.add_css_class(match def.view.kind {
            ViewKind::List => "MenuListWindow",
            ViewKind::Grid => "MenuGridWindow",
        });

        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.add_css_class("MenuRoot");
        root.set_hexpand(true);
        root.set_vexpand(true);

        let panel = gtk::Box::new(gtk::Orientation::Vertical, 0);
        panel.set_size_request(def.width() as i32, def.window.height.unwrap_or(600) as i32);
        panel.append(&root);
        if full_screen {
            panel.set_halign(panel_align(&def, Edge::Left, Edge::Right));
            panel.set_valign(panel_align(&def, Edge::Top, Edge::Bottom));
            close_on_outside_click(&window, &panel, &core, id);
        }
        window.set_child(Some(&panel));

        let entry = gtk::Entry::new();
        entry.add_css_class("MenuSearch");
        entry.set_hexpand(true);
        if let Some(placeholder) = &def.placeholder {
            entry.set_placeholder_text(Some(placeholder));
        }
        root.append(&entry);

        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let selection = gtk::SingleSelection::new(Some(store.clone()));
        selection.set_autoselect(false);
        selection.set_can_unselect(true);

        let generation = Rc::new(Cell::new(0));
        let activating = Rc::new(Cell::new(false));
        let send = {
            let core = Rc::clone(&core);
            let id = id.to_string();
            let generation = Rc::clone(&generation);
            let activating = Rc::clone(&activating);
            move |index: usize, action: Option<String>| {
                if activating.replace(true) {
                    return;
                }
                core.send(MenuCommand::Activate {
                    id: id.clone(),
                    generation: generation.get(),
                    index,
                    action,
                });
            }
        };
        let activate = {
            let send = send.clone();
            let selection = selection.clone();
            move |action: Option<String>| {
                let index = selection.selected();
                let index = if index == u32::MAX { 0 } else { index };
                send(index as usize, action);
            }
        };

        let layout = def.view.item.layout;
        let columns = match def.view.kind {
            ViewKind::List => 1,
            ViewKind::Grid => def.view.resolved_columns(),
        };
        let cell_width = (def.width() / columns.max(1)) as i32;
        let previews = Rc::new(PreviewCache::default());
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup({
            let send = send.clone();
            let selection = selection.clone();
            move |_, object| {
                let Some(list_item) = object.downcast_ref::<gtk::ListItem>() else {
                    return;
                };
                let row = MenuRow::new(layout, cell_width, Rc::clone(&previews));
                attach_row_click(&row, list_item, &send);
                attach_row_focus(&row, list_item, &selection);
                list_item.set_child(Some(&row));
            }
        });
        factory.connect_bind(|_, object| {
            let Some(list_item) = object.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let Some(row) = list_item.child().and_downcast::<MenuRow>() else {
                return;
            };
            let Some(item) = list_item.item().and_downcast::<glib::BoxedAnyObject>() else {
                return;
            };
            row.bind(&item.borrow::<MenuItem>());
        });
        factory.connect_unbind(|_, object| {
            let row = object
                .downcast_ref::<gtk::ListItem>()
                .and_then(|list_item| list_item.child())
                .and_downcast::<MenuRow>();
            if let Some(row) = row {
                row.unbind();
            }
        });

        let scrolled = gtk::ScrolledWindow::new();
        scrolled.set_vexpand(true);
        scrolled.set_hexpand(true);

        let bindings = menu_bindings(&def);

        let view: gtk::Widget = match def.view.kind {
            ViewKind::List => {
                let list = gtk::ListView::new(Some(selection.clone()), Some(factory));
                list.add_css_class("MenuList");
                let send = send.clone();
                list.connect_activate(move |_, position| send(position as usize, None));
                scrolled.set_child(Some(&list));
                list.upcast()
            }
            ViewKind::Grid => {
                let grid = gtk::GridView::new(Some(selection.clone()), Some(factory));
                grid.set_max_columns(def.view.resolved_columns());
                grid.add_css_class("MenuGrid");
                let send = send.clone();
                grid.connect_activate(move |_, position| send(position as usize, None));
                scrolled.set_child(Some(&grid));
                grid.upcast()
            }
        };
        root.append(&scrolled);

        let error = gtk::Label::new(None);
        error.add_css_class("MenuError");
        error.set_visible(false);
        error.set_xalign(0.0);
        root.append(&error);

        entry.connect_activate({
            let activate = activate.clone();
            move |_| activate(None)
        });
        entry.connect_changed({
            let core = Rc::clone(&core);
            let id = id.to_string();
            move |entry| {
                core.send(MenuCommand::Query {
                    id: id.clone(),
                    query: entry.text().to_string(),
                });
            }
        });

        let controller = gtk::EventControllerKey::new();
        controller.set_propagation_phase(gtk::PropagationPhase::Capture);
        controller.connect_key_pressed({
            let entry = entry.clone();
            let view = view.clone();
            let selection = selection.clone();
            let core = Rc::clone(&core);
            let id = id.to_string();
            let columns = def.view.resolved_columns();
            let activate = activate.clone();
            move |_, key, _, state| {
                handle_key(
                    key, state, &entry, &view, &selection, columns, &id, &core, &activate,
                    &bindings,
                )
            }
        });
        window.add_controller(controller);

        window.connect_close_request({
            let core = Rc::clone(&core);
            let id = id.to_string();
            move |_| {
                core.send(MenuCommand::Close(id.clone()));
                glib::Propagation::Proceed
            }
        });

        Self {
            window,
            store,
            selection,
            entry,
            error,
            generation,
            activating,
        }
    }

    fn present(&self) {
        self.window.present();
        let entry = self.entry.clone();
        glib::idle_add_local_once(move || {
            entry.grab_focus();
        });
    }

    fn destroy(&self) {
        self.window.destroy();
    }

    fn set_results(&mut self, generation: u64, items: Vec<MenuItem>) {
        self.generation.set(generation);
        let items: Vec<glib::BoxedAnyObject> =
            items.into_iter().map(glib::BoxedAnyObject::new).collect();
        // One splice is one change for the view, however long the list is.
        self.store.splice(0, self.store.n_items(), &items);
        if self.store.n_items() > 0 {
            self.selection.set_selected(0);
        }
        self.error.set_visible(false);
    }

    fn show_error(&mut self, message: &str) {
        self.error.set_text(message);
        self.error.set_visible(true);
    }
}

struct KeyBinding {
    menu: MenuKey,
    keys: Vec<gdk::Key>,
    action: String,
}

fn menu_bindings(def: &MenuDef) -> Vec<KeyBinding> {
    def.keys
        .iter()
        .filter_map(|(chord, action)| {
            let menu = match MenuKey::parse(chord) {
                Ok(menu) => menu,
                Err(error) => {
                    tracing::warn!(%error, chord, "ignoring an invalid menu key binding");
                    return None;
                }
            };
            let keys = resolve_keys(&menu.key);
            if keys.is_empty() {
                tracing::warn!(
                    chord,
                    key = %menu.key,
                    "ignoring a menu key with an unknown key name"
                );
                return None;
            }
            Some(KeyBinding {
                menu,
                keys,
                action: action.clone(),
            })
        })
        .collect()
}

/// Resolves a config key name against GDK key names. `enter` covers both the
/// main and keypad Return keys, and `return` covers the main one.
fn resolve_keys(name: &str) -> Vec<gdk::Key> {
    match name {
        "enter" => vec![gdk::Key::Return, gdk::Key::KP_Enter],
        "return" => vec![gdk::Key::Return],
        "kp_enter" => vec![gdk::Key::KP_Enter],
        _ => gdk::Key::from_name(name)
            .or_else(|| gdk::Key::from_name(capitalize(name)))
            .or_else(|| gdk::Key::from_name(name.to_ascii_uppercase()))
            .map(normalize_key)
            .into_iter()
            .collect(),
    }
}

/// Turns `page_up` into `Page_Up` for GDK names that use capitals.
fn capitalize(name: &str) -> String {
    name.split('_')
        .map(|part| {
            let mut characters = part.chars();
            match characters.next() {
                Some(first) => first.to_uppercase().collect::<String>() + characters.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join("_")
}

/// Undoes what Shift and Caps Lock do to a key, so `shift+j` matches the `J`
/// GTK reports and `shift+tab` its `ISO_Left_Tab`.
fn normalize_key(key: gdk::Key) -> gdk::Key {
    match key {
        gdk::Key::ISO_Left_Tab => gdk::Key::Tab,
        key => key.to_lower(),
    }
}

fn matches_binding(binding: &KeyBinding, key: gdk::Key, state: gdk::ModifierType) -> bool {
    let relevant = gdk::ModifierType::CONTROL_MASK
        | gdk::ModifierType::SHIFT_MASK
        | gdk::ModifierType::ALT_MASK
        | gdk::ModifierType::SUPER_MASK;
    let held = state & relevant;

    let key = normalize_key(key);
    binding.keys.contains(&key)
        && binding.menu.ctrl == held.contains(gdk::ModifierType::CONTROL_MASK)
        && binding.menu.shift == held.contains(gdk::ModifierType::SHIFT_MASK)
        && binding.menu.alt == held.contains(gdk::ModifierType::ALT_MASK)
        && binding.menu.logo == held.contains(gdk::ModifierType::SUPER_MASK)
}

#[allow(clippy::too_many_arguments)]
fn handle_key(
    key: gdk::Key,
    state: gdk::ModifierType,
    entry: &gtk::Entry,
    view: &gtk::Widget,
    selection: &gtk::SingleSelection,
    columns: u32,
    id: &str,
    core: &Rc<Core>,
    activate: &impl Fn(Option<String>),
    bindings: &[KeyBinding],
) -> glib::Propagation {
    if key == gdk::Key::Escape {
        core.send(MenuCommand::Close(id.to_string()));
        return glib::Propagation::Stop;
    }

    for binding in bindings {
        if matches_binding(binding, key, state) {
            activate(Some(binding.action.clone()));
            return glib::Propagation::Stop;
        }
    }

    let entry_focused = entry.has_focus();

    if matches!(key, gdk::Key::Down | gdk::Key::Tab) && entry_focused {
        // TabForward starts at the first item, unlike Down.
        view.child_focus(gtk::DirectionType::TabForward);
        return glib::Propagation::Stop;
    }

    if key == gdk::Key::Up && !entry_focused && selection.selected() < columns {
        entry.grab_focus();
        return glib::Propagation::Stop;
    }

    if matches!(key, gdk::Key::Return | gdk::Key::KP_Enter)
        && !entry_focused
        && !state.intersects(
            gdk::ModifierType::CONTROL_MASK
                | gdk::ModifierType::ALT_MASK
                | gdk::ModifierType::SUPER_MASK,
        )
    {
        activate(None);
        return glib::Propagation::Stop;
    }

    // Typing anywhere outside the search bar belongs to the search bar.
    if !entry_focused
        && !state.intersects(
            gdk::ModifierType::CONTROL_MASK
                | gdk::ModifierType::ALT_MASK
                | gdk::ModifierType::SUPER_MASK,
        )
    {
        if key == gdk::Key::BackSpace {
            entry.grab_focus();
            delete_before_cursor(entry);
            return glib::Propagation::Stop;
        }

        if let Some(character) = key.to_unicode() {
            if !character.is_control() {
                entry.grab_focus();
                insert_at_cursor(entry, character);
                return glib::Propagation::Stop;
            }
        }
    }

    glib::Propagation::Proceed
}

/// Keeps the selection on the row that has keyboard focus. The view's own cell
/// around `row` takes the focus, so the controller goes there.
fn attach_row_focus(row: &MenuRow, list_item: &gtk::ListItem, selection: &gtk::SingleSelection) {
    let row = row.downgrade();
    let list_item = list_item.downgrade();
    let selection = selection.clone();
    // Inside the factory's handlers a new cell is not in the view yet and its
    // reference is still floating. Asking for the parent there would take that
    // reference and destroy the cell, so wait until the view owns it.
    glib::idle_add_local_once(move || {
        let Some(cell) = row.upgrade().and_then(|row| row.parent()) else {
            return;
        };
        let focus = gtk::EventControllerFocus::new();
        focus.connect_enter(move |_| {
            let Some(list_item) = list_item.upgrade() else {
                return;
            };
            let position = list_item.position();
            if position != gtk::INVALID_LIST_POSITION {
                selection.set_selected(position);
            }
        });
        cell.add_controller(focus);
    });
}

/// Activates a row on a single click. The views' own single-click mode also
/// selects on hover, so clicks are handled here instead.
fn attach_row_click(
    row: &MenuRow,
    list_item: &gtk::ListItem,
    send: &(impl Fn(usize, Option<String>) + Clone + 'static),
) {
    let click = gtk::GestureClick::new();
    click.set_button(gdk::BUTTON_PRIMARY);
    // The list item owns the row, so a strong reference would be a cycle.
    let list_item = list_item.downgrade();
    let send = send.clone();
    click.connect_released(move |gesture, presses, _, _| {
        if presses != 1 {
            return;
        }
        let Some(list_item) = list_item.upgrade() else {
            return;
        };
        gesture.set_state(gtk::EventSequenceState::Claimed);
        let position = list_item.position();
        if position != gtk::INVALID_LIST_POSITION {
            send(position as usize, None);
        }
    });
    row.add_controller(click);
}

fn insert_at_cursor(entry: &gtk::Entry, character: char) {
    let mut text = entry.text().to_string();
    let position = entry.position().max(0) as usize;
    let byte = text
        .char_indices()
        .nth(position)
        .map(|(index, _)| index)
        .unwrap_or(text.len());
    text.insert(byte, character);
    entry.set_text(&text);
    entry.set_position((position + 1) as i32);
}

fn delete_before_cursor(entry: &gtk::Entry) {
    let mut text = entry.text().to_string();
    let position = entry.position().max(0) as usize;
    if position == 0 {
        return;
    }
    if let Some((byte, _)) = text.char_indices().nth(position - 1) {
        text.remove(byte);
        entry.set_text(&text);
        entry.set_position((position - 1) as i32);
    }
}

/// No anchors, or only `center`, centers the surface on the output.
fn is_anchored(def: &MenuDef, edge: Edge) -> bool {
    def.window.anchors.iter().any(|anchor| {
        matches!(
            (anchor, edge),
            (Anchor::Top, Edge::Top)
                | (Anchor::Bottom, Edge::Bottom)
                | (Anchor::Left, Edge::Left)
                | (Anchor::Right, Edge::Right)
        )
    })
}

/// Places the panel where layer-shell would put a surface with the same
/// anchors: at one edge, stretched between two, or centered.
fn panel_align(def: &MenuDef, start: Edge, end: Edge) -> gtk::Align {
    match (is_anchored(def, start), is_anchored(def, end)) {
        (true, true) => gtk::Align::Fill,
        (true, false) => gtk::Align::Start,
        (false, true) => gtk::Align::End,
        (false, false) => gtk::Align::Center,
    }
}

fn close_on_outside_click(
    window: &gtk::ApplicationWindow,
    panel: &gtk::Box,
    core: &Rc<Core>,
    id: &str,
) {
    let click = gtk::GestureClick::new();
    click.set_button(0);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    let panel = panel.downgrade();
    let core = Rc::clone(core);
    let id = id.to_string();
    click.connect_pressed(move |gesture, _, x, y| {
        let (Some(panel), Some(window)) = (panel.upgrade(), gesture.widget()) else {
            return;
        };
        // A click in a popover, such as the context menu of the search entry,
        // also passes here. Its surface may reach past the panel.
        let surface = gesture.current_event().and_then(|event| event.surface());
        if surface != window.native().and_then(|native| native.surface()) {
            return;
        }
        let inside = panel.compute_bounds(&window).is_some_and(|bounds| {
            bounds.contains_point(&gtk::graphene::Point::new(x as f32, y as f32))
        });
        if !inside {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            core.send(MenuCommand::Close(id.clone()));
        }
    });
    window.add_controller(click);
}

fn map_layer(layer: CoreLayer) -> Layer {
    match layer {
        CoreLayer::Background => Layer::Background,
        CoreLayer::Bottom => Layer::Bottom,
        CoreLayer::Top => Layer::Top,
        CoreLayer::Overlay => Layer::Overlay,
    }
}

fn map_keyboard(keyboard: Keyboard) -> KeyboardMode {
    match keyboard {
        Keyboard::None => KeyboardMode::None,
        Keyboard::OnDemand => KeyboardMode::OnDemand,
        Keyboard::Exclusive => KeyboardMode::Exclusive,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(chord: &str, key: gdk::Key, state: gdk::ModifierType) -> bool {
        let menu = MenuKey::parse(chord).unwrap();
        let binding = KeyBinding {
            keys: resolve_keys(&menu.key),
            menu,
            action: String::new(),
        };
        matches_binding(&binding, key, state)
    }

    #[test]
    fn shift_and_caps_lock_do_not_hide_a_letter_binding() {
        let ctrl = gdk::ModifierType::CONTROL_MASK;
        let shift = gdk::ModifierType::SHIFT_MASK;
        let caps = gdk::ModifierType::LOCK_MASK;

        assert!(matches("ctrl+j", gdk::Key::j, ctrl));
        assert!(matches("ctrl+j", gdk::Key::J, ctrl | caps));
        assert!(matches("ctrl+shift+j", gdk::Key::J, ctrl | shift));
        assert!(!matches("ctrl+j", gdk::Key::J, ctrl | shift));
        assert!(!matches("ctrl+shift+j", gdk::Key::j, ctrl));
    }

    #[test]
    fn named_keys_match() {
        let shift = gdk::ModifierType::SHIFT_MASK;
        assert!(matches("shift+tab", gdk::Key::ISO_Left_Tab, shift));
        assert!(matches("f5", gdk::Key::F5, gdk::ModifierType::empty()));
        assert!(matches("shift+page_up", gdk::Key::Page_Up, shift));
        assert!(matches(
            "enter",
            gdk::Key::KP_Enter,
            gdk::ModifierType::empty()
        ));
    }
}
