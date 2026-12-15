use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;

use gtk::prelude::*;
use gtk4 as gtk;
use nosh_core::WorkspaceCommand;
use nosh_core::{compare_workspaces, Core, WorkspaceModel, WorkspaceSnapshot};

const BUTTON_CLASSES: [&str; 9] = [
    "min-w-8",
    "min-h-2",
    "p-0",
    "mx-0",
    "font-semibold",
    "opacity-60",
    "transition-all",
    "duration-200",
    "ease-in-out",
];

pub struct Workspaces {
    root: gtk::Box,
    core: Rc<Core>,
    buttons: RefCell<BTreeMap<String, gtk::Button>>,
}

impl Workspaces {
    pub fn new(core: Rc<Core>) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        for class in ["Workspaces", "p-1", "mr-2", "gap-1"] {
            root.add_css_class(class);
        }

        Self {
            root,
            core,
            buttons: RefCell::new(BTreeMap::new()),
        }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    /// Shows the workspaces on `connector`. `focused` marks the workspace
    /// with keyboard focus; `active` marks the one this monitor shows, so a
    /// bar on an unfocused monitor still highlights its workspace.
    pub fn render(&self, snapshot: &WorkspaceSnapshot, connector: &str) {
        let mut items: Vec<&WorkspaceModel> = snapshot
            .workspaces
            .iter()
            .filter(|workspace| workspace.monitor.as_deref() == Some(connector))
            .collect();
        items.sort_by(|left, right| compare_workspaces(left, right));
        let active = snapshot
            .monitors
            .iter()
            .find(|monitor| monitor.connector == connector)
            .and_then(|monitor| monitor.active_workspace.as_deref());

        let mut buttons = self.buttons.borrow_mut();
        let live: HashSet<&str> = items
            .iter()
            .map(|workspace| workspace.id.as_str())
            .collect();

        buttons.retain(|id, button| {
            let keep = live.contains(id.as_str());
            if !keep {
                self.root.remove(button);
            }
            keep
        });

        let mut previous: Option<gtk::Button> = None;

        for workspace in items {
            let button = match buttons.get(&workspace.id) {
                Some(button) => button.clone(),
                None => {
                    let button = self.button(workspace);
                    buttons.insert(workspace.id.clone(), button.clone());
                    button
                }
            };

            if let Some(label) = button.child().and_downcast::<gtk::Label>() {
                if label.text() != workspace.label() {
                    label.set_text(workspace.label());
                }
            }

            set_class(&button, "focused", workspace.focused);
            set_class(&button, "active", active == Some(workspace.id.as_str()));
            set_class(&button, "urgent", workspace.urgent);

            self.root.reorder_child_after(&button, previous.as_ref());
            previous = Some(button);
        }
    }

    fn button(&self, workspace: &WorkspaceModel) -> gtk::Button {
        let button = gtk::Button::new();
        button.set_child(Some(&gtk::Label::new(Some(workspace.label()))));
        for class in BUTTON_CLASSES {
            button.add_css_class(class);
        }
        button.set_focus_on_click(false);

        let core = Rc::clone(&self.core);
        let id = workspace.id.clone();
        button.connect_clicked(move |_| {
            core.send(WorkspaceCommand::Activate(id.clone()));
        });

        self.root.append(&button);
        button
    }
}

fn set_class(widget: &impl IsA<gtk::Widget>, class: &str, enabled: bool) {
    if enabled {
        widget.add_css_class(class);
    } else {
        widget.remove_css_class(class);
    }
}
