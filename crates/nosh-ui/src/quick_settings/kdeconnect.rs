//! The KDE Connect dropdown.
//!
//! It lists the paired devices and, while it is open, the devices in reach.
//! A connected device expands into its battery, its mobile network, its
//! actions and its notification switches. A pending pairing shows its key
//! above the list without a click.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use gtk::prelude::*;
use gtk4 as gtk;
use nosh_core::kdeconnect::{DaemonState, PairState, Plugin};
use nosh_core::{Core, KdeConnectCommand, KdeConnectDevice, KdeConnectModel};

use super::dropdown::Dropdown;
use super::rows::{
    empty_state, icon_button, message_label, section, set_message, InlineForm, Row, RowButton,
    RowList,
};

pub struct KdeConnectPanel {
    dropdown: Dropdown,
    search: gtk::Button,
    /// Why there is no list: the daemon is missing, stopped or starting.
    daemon: gtk::Label,
    list: gtk::ScrolledWindow,
    known: RowList<DeviceRow>,
    known_empty: gtk::Label,
    nearby: RowList<DeviceRow>,
    nearby_empty: gtk::Label,
    message: gtk::Label,
    forget: InlineForm,
    /// The device the unpair question is about.
    forget_device: RefCell<Option<String>>,
    pairing: InlineForm,
    pairing_key: gtk::Label,
    pairing_hint: gtk::Label,
    /// The device the pairing form is about.
    pairing_device: RefCell<Option<String>>,
    details: DeviceDetails,
    /// The connected device whose details show.
    expanded: RefCell<Option<String>>,
    /// Expand the only connected device once the list fills after opening.
    expand_first: Cell<bool>,
    model: RefCell<Rc<KdeConnectModel>>,
    core: Rc<Core>,
}

impl KdeConnectPanel {
    pub fn new(
        core: Rc<Core>,
        container: &gtk::Box,
        after: &impl IsA<gtk::Widget>,
        indicator: Option<&gtk::Button>,
    ) -> Rc<Self> {
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.add_css_class("NetworkPanel");
        content.add_css_class("SliderDropdown");

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        header.add_css_class("NetworkHeader");
        let title = gtk::Label::new(Some("KDE Connect"));
        title.add_css_class("NetworkTitle");
        title.set_xalign(0.0);
        title.set_hexpand(true);
        let search = icon_button("view-refresh-symbolic", "Look for devices");
        header.append(&title);
        header.append(&search);

        let daemon = empty_state("");
        let known = RowList::new();
        let known_empty = empty_state("No paired devices");
        let nearby = RowList::new();
        let nearby_empty =
            empty_state("Open KDE Connect on the device. It has to be on the same network.");

        let forget = InlineForm::confirm("Using it again needs a new pairing.", "Unpair");
        let pairing_body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let pairing_key = gtk::Label::new(None);
        pairing_key.add_css_class("BluetoothCode");
        pairing_key.set_xalign(0.0);
        let pairing_hint = gtk::Label::new(None);
        pairing_hint.add_css_class("NetworkConfirmDetail");
        pairing_hint.set_xalign(0.0);
        pairing_hint.set_wrap(true);
        pairing_hint.set_max_width_chars(34);
        pairing_body.append(&pairing_key);
        pairing_body.append(&pairing_hint);
        let pairing = InlineForm::new(&pairing_body, "Pair", "suggested-action");
        pairing.widget().set_visible(false);

        let rows = gtk::Box::new(gtk::Orientation::Vertical, 1);
        rows.add_css_class("NetworkList");
        // At the top, where showing it scrolls to. Inside the list, so a long
        // name wraps instead of widening the window.
        rows.append(pairing.widget());
        rows.append(&section("Devices"));
        rows.append(&known_empty);
        rows.append(known.widget());
        rows.append(&section("Nearby"));
        rows.append(&nearby_empty);
        rows.append(nearby.widget());

        let list = gtk::ScrolledWindow::new();
        list.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        list.set_min_content_height(110);
        list.set_max_content_height(380);
        list.set_propagate_natural_height(true);
        list.set_child(Some(&rows));

        let message = message_label();
        content.append(&header);
        content.append(&daemon);
        content.append(&list);
        content.append(&message);

        let dropdown = Dropdown::new(container, after, indicator);
        dropdown.set_child(&content);

        let panel = Rc::new_cyclic(|panel: &Weak<Self>| Self {
            dropdown,
            search,
            daemon,
            list,
            known,
            known_empty,
            nearby,
            nearby_empty,
            message,
            forget,
            forget_device: RefCell::new(None),
            pairing,
            pairing_key,
            pairing_hint,
            pairing_device: RefCell::new(None),
            details: DeviceDetails::new(panel.clone()),
            expanded: RefCell::new(None),
            expand_first: Cell::new(false),
            model: RefCell::default(),
            core,
        });
        panel.connect();
        panel
    }

    fn connect(self: &Rc<Self>) {
        let on = |action: fn(&Self)| {
            let panel = Rc::downgrade(self);
            move || {
                if let Some(panel) = panel.upgrade() {
                    action(&panel);
                }
            }
        };

        let search = on(|panel| {
            panel.show_message("");
            panel.core.send(KdeConnectCommand::Discover);
        });
        self.search.connect_clicked(move |_| search());

        self.forget.connect_cancel(on(|panel| {
            panel.close_forget();
        }));
        self.forget.connect_accept(on(|panel| {
            if let Some(device) = panel.close_forget() {
                panel.core.send(KdeConnectCommand::Unpair(device));
            }
        }));

        self.pairing.connect_cancel(on(|panel| {
            if let Some(device) = panel.pairing_device.borrow().clone() {
                panel.core.send(KdeConnectCommand::CancelPairing(device));
            }
        }));
        self.pairing.connect_accept(on(|panel| {
            if let Some(device) = panel.pairing_device.borrow().clone() {
                panel.core.send(KdeConnectCommand::AcceptPairing(device));
            }
        }));
    }

    /// Moves the page below another toggle row after the grid reflows.
    pub fn set_after(&self, after: &impl IsA<gtk::Widget>) {
        self.dropdown.set_after(after);
    }

    pub fn is_open(&self) -> bool {
        self.dropdown.is_open()
    }

    pub fn set_open(self: &Rc<Self>, open: bool) {
        if self.dropdown.is_open() == open {
            return;
        }
        self.dropdown.set_open(open);
        self.core.send(KdeConnectCommand::SetDetails(open));
        if !open {
            self.close_forget();
            self.collapse();
            return;
        }
        self.show_message("");
        self.expand_first.set(true);
        let model = Rc::clone(&self.model.borrow());
        self.show(&model);
    }

    pub fn render(self: &Rc<Self>, model: &KdeConnectModel) {
        let model = Rc::new(model.clone());
        self.model.replace(Rc::clone(&model));
        if self.dropdown.is_open() {
            self.show(&model);
        }
    }

    pub fn show_message(&self, text: &str) {
        set_message(&self.message, text);
    }

    fn show(self: &Rc<Self>, model: &KdeConnectModel) {
        let running = model.is_running();
        self.search.set_sensitive(running);
        self.list.set_visible(running);
        set_message(
            &self.daemon,
            match model.daemon {
                DaemonState::Missing => "KDE Connect is not installed",
                DaemonState::Stopped => "KDE Connect is not running",
                DaemonState::Starting => "Starting KDE Connect",
                DaemonState::Running => "",
            },
        );

        let (known, nearby): (Vec<_>, Vec<_>) = model
            .devices
            .iter()
            .cloned()
            .partition(KdeConnectDevice::is_paired);
        self.known_empty.set_visible(known.is_empty());
        self.nearby_empty.set_visible(nearby.is_empty());
        let create = || DeviceRow::new(Rc::downgrade(self));
        self.known.update(&known, create);
        self.nearby.update(&nearby, create);

        self.show_forms(model);
    }

    /// Keeps the forms in step with the devices they are about.
    fn show_forms(&self, model: &KdeConnectModel) {
        let gone = self
            .forget_device
            .borrow()
            .as_ref()
            .is_some_and(|id| model.device(id).is_none_or(|device| !device.is_paired()));
        if gone {
            self.close_forget();
        }

        let connected: Vec<&KdeConnectDevice> = model.connected().collect();
        let expanded = self.expanded.borrow().clone();
        match expanded.and_then(|id| model.device(&id)) {
            Some(device) if device.is_connected() => self.details.render(device),
            Some(_) | None => {
                self.collapse();
                if self.expand_first.get() && self.forget_device.borrow().is_none() {
                    if let [device] = connected.as_slice() {
                        self.expand(device);
                    }
                }
            }
        }
        // A daemon that just started reports itself before its devices.
        if model.is_running() && !model.devices.is_empty() {
            self.expand_first.set(false);
        }

        let pending = model
            .devices
            .iter()
            .find(|device| device.pair_state.is_pending());
        match pending {
            Some(device) => self.show_pairing(device),
            None => self.close_pairing(),
        }
    }

    fn device_clicked(&self, device: &KdeConnectDevice) {
        self.show_message("");
        let id = device.id.clone();
        match device.pair_state {
            PairState::Paired if device.reachable => {
                if self.expanded.borrow().as_deref() == Some(device.id.as_str()) {
                    self.collapse();
                } else {
                    self.close_forget();
                    self.expand(device);
                }
            }
            // It may only be waiting for an announcement.
            PairState::Paired => self.core.send(KdeConnectCommand::Discover),
            PairState::NotPaired => self.core.send(KdeConnectCommand::RequestPairing(id)),
            PairState::Requested => self.core.send(KdeConnectCommand::CancelPairing(id)),
            PairState::RequestedByPeer => {}
        }
    }

    fn expand(&self, device: &KdeConnectDevice) {
        self.details.render(device);
        self.known.show_form(&device.id, self.details.widget());
        *self.expanded.borrow_mut() = Some(device.id.clone());
    }

    fn collapse(&self) {
        if self.expanded.borrow_mut().take().is_some() {
            self.known.hide_form();
        }
    }

    fn ask_forget(&self, device: &KdeConnectDevice) {
        self.show_message("");
        self.collapse();
        self.close_forget();
        self.forget.set_title(&format!("Unpair {}?", device.name));
        self.known.show_form(&device.id, self.forget.widget());
        *self.forget_device.borrow_mut() = Some(device.id.clone());
        self.forget.focus_cancel();
    }

    fn close_forget(&self) -> Option<String> {
        let device = self.forget_device.borrow_mut().take()?;
        self.known.hide_form();
        Some(device)
    }

    fn show_pairing(&self, device: &KdeConnectDevice) {
        let asked = device.pair_state == PairState::RequestedByPeer;
        let (title, hint) = if asked {
            (
                format!("Pair with {}?", device.name),
                "Pair only if the device shows the same key.",
            )
        } else {
            (
                format!("Waiting for {}", device.name),
                "Accept on the device if it shows the same key.",
            )
        };
        self.pairing.set_title(&title);
        self.pairing_key.set_text(&device.verification_key);
        self.pairing_key
            .set_visible(!device.verification_key.is_empty());
        self.pairing_hint.set_text(hint);
        self.pairing.set_accept_visible(asked);

        let shown = self.pairing_device.borrow().as_deref() == Some(device.id.as_str());
        if !shown {
            self.pairing.widget().set_visible(true);
            self.list.vadjustment().set_value(0.0);
            *self.pairing_device.borrow_mut() = Some(device.id.clone());
            self.pairing.focus_cancel();
        }
    }

    fn close_pairing(&self) {
        if self.pairing_device.borrow_mut().take().is_some() {
            self.pairing.widget().set_visible(false);
        }
    }
}

/// The battery, network, actions and switches of the expanded device.
struct DeviceDetails {
    root: gtk::Box,
    battery: Stat,
    cellular: Stat,
    link: Stat,
    actions: gtk::Box,
    ring: gtk::Button,
    clipboard: gtk::Button,
    browse: gtk::Button,
    browse_label: gtk::Label,
    switches: Vec<(Plugin, gtk::Box, gtk::Switch)>,
    /// The device shown, which the buttons and switches act on.
    device: Rc<RefCell<Option<String>>>,
    updating: Rc<Cell<bool>>,
}

impl DeviceDetails {
    fn new(panel: Weak<KdeConnectPanel>) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
        root.add_css_class("KdeConnectDetails");

        let stats = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        let battery = Stat::new();
        let cellular = Stat::new();
        let link = Stat::new();
        for stat in [&battery, &cellular, &link] {
            stats.append(&stat.root);
        }

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        actions.set_homogeneous(true);
        let (ring, _) = action_button("find-location-symbolic", "Ring");
        ring.set_tooltip_text(Some("Rings the device, also when it is silent"));
        let (clipboard, _) = action_button("edit-paste-symbolic", "Clipboard");
        clipboard.set_tooltip_text(Some("Send this computer's clipboard"));
        let (browse, browse_label) = action_button("folder-symbolic", "Files");
        browse.set_tooltip_text(Some("Browse the device's files"));
        for button in [&ring, &clipboard, &browse] {
            actions.append(button);
        }

        root.append(&stats);
        root.append(&actions);

        let device: Rc<RefCell<Option<String>>> = Rc::default();
        let updating = Rc::new(Cell::new(false));
        let send = |command: fn(String) -> KdeConnectCommand| {
            let panel = panel.clone();
            let device = Rc::clone(&device);
            move |_: &gtk::Button| {
                let id = device.borrow().clone();
                if let (Some(panel), Some(id)) = (panel.upgrade(), id) {
                    panel.show_message("");
                    panel.core.send(command(id));
                }
            }
        };
        ring.connect_clicked(send(KdeConnectCommand::Ring));
        clipboard.connect_clicked(send(KdeConnectCommand::SendClipboard));
        browse.connect_clicked(send(KdeConnectCommand::Browse));

        let mut switches = Vec::new();
        for plugin in Plugin::ALL {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            row.add_css_class("KdeConnectSwitchRow");
            let label = gtk::Label::new(Some(plugin.label()));
            label.add_css_class("NetworkSwitchLabel");
            label.set_xalign(0.0);
            label.set_hexpand(true);
            let switch = gtk::Switch::new();
            switch.add_css_class("NetworkSwitch");
            switch.set_valign(gtk::Align::Center);
            row.append(&label);
            row.append(&switch);
            root.append(&row);

            let panel = panel.clone();
            let device = Rc::clone(&device);
            let updating = Rc::clone(&updating);
            switch.connect_active_notify(move |switch| {
                if updating.get() {
                    return;
                }
                let id = device.borrow().clone();
                if let (Some(panel), Some(id)) = (panel.upgrade(), id) {
                    panel.show_message("");
                    panel.core.send(KdeConnectCommand::SetPlugin {
                        device: id,
                        plugin,
                        enabled: switch.is_active(),
                    });
                }
            });
            switches.push((plugin, row, switch));
        }

        Self {
            root,
            battery,
            cellular,
            link,
            actions,
            ring,
            clipboard,
            browse,
            browse_label,
            switches,
            device,
            updating,
        }
    }

    fn widget(&self) -> &gtk::Box {
        &self.root
    }

    fn render(&self, device: &KdeConnectDevice) {
        *self.device.borrow_mut() = Some(device.id.clone());

        match device.battery {
            Some(battery) => self.battery.show(&battery.icon_name(), &battery.label()),
            None => self.battery.hide(),
        }
        match &device.cellular {
            Some(cellular) => self.cellular.show(cellular.icon_name(), &cellular.network),
            None => self.cellular.hide(),
        }
        match device.link {
            Some(link) => self.link.show(link.icon_name(), link.label()),
            None => self.link.hide(),
        }

        self.ring.set_visible(device.can_ring);
        self.clipboard.set_visible(device.can_send_clipboard);
        self.browse.set_visible(device.can_browse);
        self.browse.set_sensitive(!device.mounting);
        self.browse_label
            .set_text(if device.mounting { "Opening" } else { "Files" });
        self.actions
            .set_visible(device.can_ring || device.can_send_clipboard || device.can_browse);

        self.updating.set(true);
        for (plugin, row, switch) in &self.switches {
            let state = device.plugin(*plugin);
            row.set_visible(state.is_some());
            switch.set_active(state.unwrap_or(false));
        }
        self.updating.set(false);
    }
}

/// An icon and a short value, such as the battery charge.
struct Stat {
    root: gtk::Box,
    icon: gtk::Image,
    label: gtk::Label,
}

impl Stat {
    fn new() -> Self {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        root.add_css_class("KdeConnectStat");
        let icon = gtk::Image::new();
        let label = gtk::Label::new(None);
        root.append(&icon);
        root.append(&label);
        root.set_visible(false);
        Self { root, icon, label }
    }

    fn show(&self, icon: &str, text: &str) {
        self.icon.set_icon_name(Some(icon));
        self.label.set_text(text);
        self.root.set_visible(true);
    }

    fn hide(&self) {
        self.root.set_visible(false);
    }
}

fn action_button(icon: &str, label: &str) -> (gtk::Button, gtk::Label) {
    let button = gtk::Button::new();
    button.add_css_class("KdeConnectAction");
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 5);
    content.set_halign(gtk::Align::Center);
    let label = gtk::Label::new(Some(label));
    content.append(&gtk::Image::from_icon_name(icon));
    content.append(&label);
    button.set_child(Some(&content));
    (button, label)
}

struct DeviceRow {
    root: gtk::Box,
    icon: gtk::Image,
    row: RowButton,
    forget: gtk::Button,
    device: Rc<RefCell<Option<KdeConnectDevice>>>,
}

impl DeviceRow {
    fn new(panel: Weak<KdeConnectPanel>) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        let row = RowButton::new();
        let icon = gtk::Image::new();
        icon.add_css_class("BluetoothIcon");
        row.content.prepend(&icon);
        let forget = icon_button("user-trash-symbolic", "Unpair this device");
        forget.set_valign(gtk::Align::Center);
        root.append(&row.button);
        root.append(&forget);

        let device: Rc<RefCell<Option<KdeConnectDevice>>> = Rc::default();
        let on_click = |action: fn(&KdeConnectPanel, &KdeConnectDevice)| {
            let panel = panel.clone();
            let device = Rc::clone(&device);
            move |_: &gtk::Button| {
                let device = device.borrow().clone();
                if let (Some(panel), Some(device)) = (panel.upgrade(), device) {
                    action(&panel, &device);
                }
            }
        };
        row.button
            .connect_clicked(on_click(KdeConnectPanel::device_clicked));
        forget.connect_clicked(on_click(KdeConnectPanel::ask_forget));

        Self {
            root,
            icon,
            row,
            forget,
            device,
        }
    }
}

impl Row for DeviceRow {
    type Model = KdeConnectDevice;

    fn key(device: &KdeConnectDevice) -> &str {
        &device.id
    }

    fn widget(&self) -> gtk::Widget {
        self.root.clone().upcast()
    }

    fn update(&self, device: &KdeConnectDevice) {
        if self.device.borrow().as_ref() == Some(device) {
            return;
        }
        *self.device.borrow_mut() = Some(device.clone());
        self.icon.set_icon_name(Some(device.kind.icon_name()));
        let connected = device.is_connected();
        let status = if device.pair_state == PairState::NotPaired {
            "Pair".to_string()
        } else {
            device.status()
        };
        self.row.update(
            &device.name,
            &status,
            connected,
            connected && !device.mounting,
        );
        self.forget.set_visible(device.is_paired());
    }
}
