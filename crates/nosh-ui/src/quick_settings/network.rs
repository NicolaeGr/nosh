//! The network and VPN dropdowns.
//!
//! Both open inline under the row that owns the toggle. The network panel is
//! the only place that asks the core for the access point list: opening it sends
//! `WifiScan`; closing it sends `WifiSetDetails(false)`, so a closed dropdown
//! costs no bus traffic and no radio scans.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use gtk::prelude::*;
use gtk4 as gtk;
use nosh_core::{
    ssid_to_utf8, AccessPointModel, Core, DeviceState, NetworkCommand, NetworkModel,
    VpnProfileModel, WiredDeviceModel,
};

use super::dropdown::Dropdown;
use super::rows::{
    empty_state, icon_button, message_label, row_labels, section, set_class, set_message,
    InlineForm, Row, RowButton, RowList,
};

/// The last network state, shared by the toggles and both pages.
pub(crate) type SharedModel = Rc<RefCell<Rc<NetworkModel>>>;

pub struct NetworkPanel {
    dropdown: Dropdown,
    airplane_note: gtk::Label,
    wired: RowList<WiredRow>,
    wired_empty: gtk::Label,
    wifi: RowList<WifiRow>,
    wifi_empty: gtk::Label,
    message: gtk::Label,
    wifi_switch: gtk::Switch,
    password: InlineForm,
    password_entry: gtk::PasswordEntry,
    forget: InlineForm,
    /// The raw SSID the open form is for.
    form_ssid: RefCell<Option<Vec<u8>>>,
    /// Networks that refused the password in their saved profile. A click on
    /// one asks for the password instead of failing the same way again.
    refused: RefCell<HashSet<Vec<u8>>>,
    core: Rc<Core>,
    updating: Cell<bool>,
    model: SharedModel,
}

impl NetworkPanel {
    pub fn new(
        core: Rc<Core>,
        model: SharedModel,
        container: &gtk::Box,
        after: &impl IsA<gtk::Widget>,
        indicator: Option<&gtk::Button>,
    ) -> Rc<Self> {
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.add_css_class("NetworkPanel");
        content.add_css_class("SliderDropdown");

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        header.add_css_class("NetworkHeader");

        let title = gtk::Label::new(Some("Network"));
        title.add_css_class("NetworkTitle");
        title.set_xalign(0.0);
        title.set_hexpand(true);

        let wifi_label = gtk::Label::new(Some("Wi-Fi"));
        wifi_label.add_css_class("NetworkSwitchLabel");
        let wifi_switch = gtk::Switch::new();
        wifi_switch.add_css_class("NetworkSwitch");
        wifi_switch.set_valign(gtk::Align::Center);

        let refresh = icon_button("view-refresh-symbolic", "Scan for networks");

        header.append(&title);
        header.append(&wifi_label);
        header.append(&wifi_switch);
        header.append(&refresh);

        let airplane_note = empty_state("Airplane mode is on. Wired connections stay available.");
        airplane_note.set_visible(false);
        let wired = RowList::new();
        let wired_empty = empty_state("No wired devices");
        let wifi = RowList::new();
        let wifi_empty = empty_state("");

        let list = gtk::Box::new(gtk::Orientation::Vertical, 1);
        list.add_css_class("NetworkList");
        list.append(&airplane_note);
        list.append(&section("Wired"));
        list.append(&wired_empty);
        list.append(wired.widget());
        list.append(&section("Wi-Fi"));
        list.append(&wifi_empty);
        list.append(wifi.widget());

        let scrolled = gtk::ScrolledWindow::new();
        scrolled.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scrolled.set_min_content_height(110);
        scrolled.set_max_content_height(340);
        scrolled.set_propagate_natural_height(true);
        scrolled.set_child(Some(&list));

        let message = message_label();

        let password_entry = gtk::PasswordEntry::new();
        password_entry.set_placeholder_text(Some("Password"));
        let password = InlineForm::new(&password_entry, "Connect", "suggested-action");
        let forget = InlineForm::confirm(
            "The saved password and settings are deleted. Connecting again needs the password.",
            "Forget",
        );

        content.append(&header);
        content.append(&scrolled);
        content.append(&message);

        let dropdown = Dropdown::new(container, after, indicator);
        dropdown.set_child(&content);

        let panel = Rc::new(Self {
            dropdown,
            airplane_note,
            wired,
            wired_empty,
            wifi,
            wifi_empty,
            message,
            wifi_switch,
            password,
            password_entry,
            forget,
            form_ssid: RefCell::new(None),
            refused: RefCell::new(HashSet::new()),
            core,
            updating: Cell::new(false),
            model,
        });

        {
            let panel = Rc::clone(&panel);
            panel.clone().password.connect_cancel(move || {
                // The next click tries the saved password again.
                if let Some(ssid) = panel.close_form() {
                    panel.refused.borrow_mut().remove(&ssid);
                }
            });
        }
        {
            let panel = Rc::clone(&panel);
            panel
                .clone()
                .password
                .connect_accept(move || panel.submit_password());
        }
        {
            let panel = Rc::clone(&panel);
            panel
                .clone()
                .password_entry
                .connect_activate(move |_| panel.submit_password());
        }
        {
            let panel = Rc::clone(&panel);
            panel.clone().forget.connect_cancel(move || {
                panel.close_form();
            });
        }
        {
            let panel = Rc::clone(&panel);
            panel.clone().forget.connect_accept(move || {
                if let Some(ssid) = panel.close_form() {
                    panel.refused.borrow_mut().remove(&ssid);
                    panel.core.send(NetworkCommand::WifiForget(ssid));
                }
            });
        }
        {
            let panel = Rc::clone(&panel);
            refresh.connect_clicked(move |_| {
                panel.scan();
            });
        }
        {
            let panel = Rc::clone(&panel);
            panel
                .clone()
                .wifi_switch
                .connect_active_notify(move |switch| {
                    if panel.updating.get() {
                        return;
                    }
                    panel.show_message("");
                    panel
                        .core
                        .send(NetworkCommand::WifiSetEnabled(switch.is_active()));
                });
        }

        panel
    }

    /// Moves the page below another toggle row after the grid reflows.
    pub fn set_after(&self, after: &impl IsA<gtk::Widget>) {
        self.dropdown.set_after(after);
    }

    pub fn is_open(&self) -> bool {
        self.dropdown.is_open()
    }

    /// Opening asks for access points. Closing releases them.
    pub fn set_open(self: &Rc<Self>, open: bool) {
        if self.dropdown.is_open() == open {
            return;
        }
        if !open {
            self.close_form();
            self.dropdown.set_open(false);
            self.core.send(NetworkCommand::WifiSetDetails(false));
            return;
        }

        self.show_message("");
        if !self.scan() {
            self.core.send(NetworkCommand::WifiSetDetails(true));
        }
        self.dropdown.set_open(true);
        self.render();
    }

    /// Show the shared model.
    pub fn render(self: &Rc<Self>) {
        let model = Rc::clone(&self.model.borrow());
        if let Some(ssid) = connected_ssid(&model) {
            self.refused
                .borrow_mut()
                .retain(|refused| ssid_to_utf8(refused) != ssid);
            // It came up after all, for example on a retry.
            let asking = self.form_ssid.borrow().as_deref().map(ssid_to_utf8);
            if asking.as_deref() == Some(ssid) && self.password.widget().parent().is_some() {
                self.close_form();
            }
        }
        // Wi-Fi can come back on inside airplane mode, as on a phone. On a
        // machine whose only radio is Wi-Fi, turning it off is airplane mode.
        self.wifi_switch.set_sensitive(model.wifi.available);
        self.sync_switches();

        if !self.dropdown.is_open() {
            return;
        }

        self.airplane_note.set_visible(model.airplane.enabled);
        self.wired_empty.set_visible(model.wired.is_empty());
        self.wired
            .update(&model.wired, || WiredRow::new(Rc::downgrade(self)));

        let wifi = &model.wifi;
        let empty = if !wifi.available {
            "No Wi-Fi hardware"
        } else if !wifi.enabled {
            "Wi-Fi is off"
        } else if !wifi.access_points.is_empty() {
            ""
        } else if wifi.scanning {
            "Scanning for networks"
        } else {
            "No Wi-Fi networks available"
        };
        set_message(&self.wifi_empty, empty);
        let usable = wifi.available && wifi.enabled;
        if !usable {
            self.close_form();
        }
        let entries: Vec<WifiEntry> = wifi
            .access_points
            .iter()
            .filter(|_| usable)
            .map(|network| WifiEntry {
                network: network.clone(),
                state: network.active.then_some(wifi.state),
            })
            .collect();
        self.wifi
            .update(&entries, || WifiRow::new(Rc::downgrade(self)));
    }

    /// Put every switch back to what the core last reported. A switch moves
    /// on the click, before the command has run.
    pub fn sync_switches(&self) {
        let enabled = self.model.borrow().wifi.enabled;
        self.updating.set(true);
        self.wifi_switch.set_active(enabled);
        self.updating.set(false);
        self.wired.for_each(WiredRow::sync);
    }

    pub fn show_message(&self, text: &str) {
        set_message(&self.message, text);
    }

    /// A network did not come up. When its password was refused, ask for it
    /// now if the page is open, or on the next click.
    pub fn activation_failed(self: &Rc<Self>, ssid: &[u8], needs_password: bool) {
        if !needs_password {
            return;
        }
        self.refused.borrow_mut().insert(ssid.to_vec());
        // Leave a form the user is already filling in alone.
        if !self.dropdown.is_open() || self.form_ssid.borrow().is_some() {
            return;
        }
        let model = Rc::clone(&self.model.borrow());
        let network = model
            .wifi
            .access_points
            .iter()
            .find(|network| network.ssid_bytes == ssid && network.requires_password);
        if let Some(network) = network {
            self.ask_password(network);
        }
    }

    /// Returns whether a scan makes sense now, and asks for it.
    fn scan(&self) -> bool {
        let usable = {
            let model = self.model.borrow();
            model.wifi.available && model.wifi.enabled && !model.airplane.enabled
        };
        if usable {
            self.core.send(NetworkCommand::WifiScan);
        }
        usable
    }

    fn network_clicked(&self, network: &AccessPointModel) {
        self.show_message("");
        let refused = self.refused.borrow().contains(&network.ssid_bytes);
        match click_action(network, refused) {
            ClickAction::Disconnect => self.core.send(NetworkCommand::WifiDeactivate),
            ClickAction::Connect => {
                self.close_form();
                self.core.send(NetworkCommand::WifiActivate {
                    ssid: network.ssid_bytes.clone(),
                    password: None,
                });
            }
            ClickAction::AskPassword => self.ask_password(network),
            ClickAction::Explain(text) => self.show_message(text),
        }
    }

    fn ask_password(&self, network: &AccessPointModel) {
        self.password
            .set_title(&format!("Password for {}", network.display_name()));
        self.open_form(network, &self.password);
        self.password_entry.grab_focus();
    }

    fn ask_forget(&self, network: &AccessPointModel) {
        self.show_message("");
        self.forget
            .set_title(&format!("Forget {}?", network.display_name()));
        self.open_form(network, &self.forget);
        self.forget.focus_cancel();
    }

    fn open_form(&self, network: &AccessPointModel, form: &InlineForm) {
        self.close_form();
        *self.form_ssid.borrow_mut() = Some(network.ssid_bytes.clone());
        self.wifi.show_form(&network.id, form.widget());
    }

    /// Returns the SSID the form was for.
    fn close_form(&self) -> Option<Vec<u8>> {
        let ssid = self.form_ssid.borrow_mut().take()?;
        self.wifi.hide_form();
        self.password_entry.set_text("");
        Some(ssid)
    }

    fn submit_password(&self) {
        let password = self.password_entry.text().to_string();
        if password.is_empty() {
            self.password_entry.grab_focus();
            return;
        }
        let Some(ssid) = self.close_form() else {
            return;
        };
        self.show_message("");
        self.refused.borrow_mut().remove(&ssid);
        self.core.send(NetworkCommand::WifiActivate {
            ssid,
            password: Some(password),
        });
    }
}

/// What a click on a Wi-Fi network does.
#[derive(Debug, PartialEq, Eq)]
enum ClickAction {
    Disconnect,
    Connect,
    AskPassword,
    Explain(&'static str),
}

/// `refused` says that the network refused the saved password.
fn click_action(network: &AccessPointModel, refused: bool) -> ClickAction {
    if network.active {
        ClickAction::Disconnect
    } else if network.ssid_bytes.is_empty() {
        ClickAction::Explain("Hidden networks need an existing connection profile.")
    } else if network.security.is_enterprise() && !network.has_saved_profile {
        ClickAction::Explain(
            "Enterprise networks need an existing 802.1X profile. Create one in NetworkManager first.",
        )
    } else if network.requires_password && (refused || !network.has_saved_profile) {
        ClickAction::AskPassword
    } else {
        ClickAction::Connect
    }
}

/// The network Wi-Fi is fully connected to. `active_ssid` alone is already set
/// while it connects.
pub(crate) fn connected_ssid(model: &NetworkModel) -> Option<&str> {
    model
        .wifi
        .active_ssid
        .as_deref()
        .filter(|_| model.wifi.state.is_active())
}

struct WiredRow {
    root: gtk::Box,
    name: gtk::Label,
    status: gtk::Label,
    toggle: gtk::Switch,
    model: Rc<RefCell<Option<WiredDeviceModel>>>,
    updating: Rc<Cell<bool>>,
}

impl WiredRow {
    fn new(panel: std::rc::Weak<NetworkPanel>) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        root.add_css_class("NetworkItem");
        let (name, status) = row_labels();
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let toggle = gtk::Switch::new();
        toggle.add_css_class("NetworkSwitch");
        toggle.set_valign(gtk::Align::Center);
        root.append(&name);
        root.append(&status);
        root.append(&toggle);

        let model: Rc<RefCell<Option<WiredDeviceModel>>> = Rc::default();
        let updating = Rc::new(Cell::new(false));
        {
            let model = Rc::clone(&model);
            let updating = Rc::clone(&updating);
            toggle.connect_active_notify(move |switch| {
                if updating.get() {
                    return;
                }
                let interface = model
                    .borrow()
                    .as_ref()
                    .map(|device| device.interface.clone());
                if let (Some(panel), Some(interface)) = (panel.upgrade(), interface) {
                    panel.show_message("");
                    panel.core.send(NetworkCommand::WiredSetEnabled {
                        interface,
                        enabled: switch.is_active(),
                    });
                }
            });
        }

        Self {
            root,
            name,
            status,
            toggle,
            model,
            updating,
        }
    }

    fn sync(&self) {
        let enabled = self.model.borrow().as_ref().map(|device| device.enabled);
        if let Some(enabled) = enabled {
            self.updating.set(true);
            self.toggle.set_active(enabled);
            self.updating.set(false);
        }
    }
}

impl Row for WiredRow {
    type Model = WiredDeviceModel;

    fn key(device: &WiredDeviceModel) -> &str {
        &device.interface
    }

    fn widget(&self) -> gtk::Widget {
        self.root.clone().upcast()
    }

    fn update(&self, device: &WiredDeviceModel) {
        if self.model.borrow().as_ref() != Some(device) {
            *self.model.borrow_mut() = Some(device.clone());
            self.name.set_text(device.title());
            self.status.set_text(&wired_status(device));
            set_class(&self.status, "Connected", device.connected);
            self.toggle.set_tooltip_text(Some(if device.enabled {
                "Turn off this wired interface"
            } else {
                "Turn on this wired interface"
            }));
        }
        self.sync();
    }
}

#[derive(Clone, PartialEq, Eq)]
struct WifiEntry {
    network: AccessPointModel,
    /// The device state, for the network it is on.
    state: Option<DeviceState>,
}

struct WifiRow {
    root: gtk::Box,
    row: RowButton,
    lock: gtk::Image,
    forget: gtk::Button,
    entry: Rc<RefCell<Option<WifiEntry>>>,
}

impl WifiRow {
    fn new(panel: std::rc::Weak<NetworkPanel>) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        let row = RowButton::new();
        let lock = gtk::Image::from_icon_name("changes-prevent-symbolic");
        lock.add_css_class("NetworkLock");
        row.content.append(&lock);
        let forget = icon_button("user-trash-symbolic", "Forget this network");
        forget.set_valign(gtk::Align::Center);
        root.append(&row.button);
        root.append(&forget);

        let entry: Rc<RefCell<Option<WifiEntry>>> = Rc::default();
        let on_click = |action: fn(&NetworkPanel, &AccessPointModel)| {
            let panel = panel.clone();
            let entry = Rc::clone(&entry);
            move |_: &gtk::Button| {
                let network = entry.borrow().as_ref().map(|entry| entry.network.clone());
                if let (Some(panel), Some(network)) = (panel.upgrade(), network) {
                    action(&panel, &network);
                }
            }
        };
        row.button
            .connect_clicked(on_click(NetworkPanel::network_clicked));
        forget.connect_clicked(on_click(NetworkPanel::ask_forget));

        Self {
            root,
            row,
            lock,
            forget,
            entry,
        }
    }
}

impl Row for WifiRow {
    type Model = WifiEntry;

    fn key(entry: &WifiEntry) -> &str {
        &entry.network.id
    }

    fn widget(&self) -> gtk::Widget {
        self.root.clone().upcast()
    }

    fn update(&self, entry: &WifiEntry) {
        if self.entry.borrow().as_ref() == Some(entry) {
            return;
        }
        *self.entry.borrow_mut() = Some(entry.clone());
        let network = &entry.network;
        self.row.update(
            network.display_name(),
            &wifi_status(entry),
            network.active,
            entry.state.is_some_and(DeviceState::is_active),
        );
        self.lock
            .set_visible(!network.active && network.requires_password);
        self.lock.set_tooltip_text(Some(network.security.label()));
        self.forget.set_visible(network.has_saved_profile);
    }
}

/// The VPN page. It has no scan and no side effects on open.
pub struct VpnPanel {
    dropdown: Dropdown,
    list: RowList<VpnRow>,
    empty: gtk::Label,
    message: gtk::Label,
    confirm: InlineForm,
    confirm_uuid: RefCell<Option<String>>,
    core: Rc<Core>,
    model: SharedModel,
}

impl VpnPanel {
    pub fn new(
        core: Rc<Core>,
        model: SharedModel,
        container: &gtk::Box,
        after: &impl IsA<gtk::Widget>,
        indicator: Option<&gtk::Button>,
    ) -> Rc<Self> {
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.add_css_class("NetworkPanel");
        content.add_css_class("SliderDropdown");

        let title = gtk::Label::new(Some("VPN"));
        title.add_css_class("NetworkTitle");
        title.set_xalign(0.0);
        title.add_css_class("NetworkHeader");

        let list = RowList::new();
        let empty = empty_state("No VPN profiles configured");
        let column = gtk::Box::new(gtk::Orientation::Vertical, 1);
        column.add_css_class("NetworkList");
        column.append(&section("Connections"));
        column.append(&empty);
        column.append(list.widget());

        let message = message_label();
        let confirm = InlineForm::confirm(
            "NetworkManager did not start this tunnel, so it cannot start it again. You may need to start it from its own system service.",
            "Stop Anyway",
        );

        content.append(&title);
        content.append(&column);
        content.append(&message);

        let dropdown = Dropdown::new(container, after, indicator);
        dropdown.set_child(&content);

        let panel = Rc::new(Self {
            dropdown,
            list,
            empty,
            message,
            confirm,
            confirm_uuid: RefCell::new(None),
            core,
            model,
        });

        {
            let panel = Rc::clone(&panel);
            panel.clone().confirm.connect_cancel(move || {
                panel.close_confirm();
            });
        }
        {
            let panel = Rc::clone(&panel);
            panel.clone().confirm.connect_accept(move || {
                if let Some(uuid) = panel.close_confirm() {
                    panel.core.send(NetworkCommand::VpnDeactivate(uuid));
                }
            });
        }

        panel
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
        if !open {
            self.close_confirm();
            self.dropdown.set_open(false);
            return;
        }
        self.show_message("");
        self.dropdown.set_open(true);
        self.render();
    }

    /// Show the shared model.
    pub fn render(self: &Rc<Self>) {
        if !self.dropdown.is_open() {
            return;
        }
        let model = Rc::clone(&self.model.borrow());
        let profiles = &model.vpn.profiles;
        let confirm = self.confirm_uuid.borrow().clone();
        if let Some(uuid) = confirm {
            // The tunnel went down by itself: nothing left to confirm.
            if !profiles
                .iter()
                .any(|profile| profile.uuid == uuid && profile.active && profile.external)
            {
                self.close_confirm();
            }
        }
        self.empty.set_visible(profiles.is_empty());
        self.list
            .update(profiles, || VpnRow::new(Rc::downgrade(self)));
    }

    pub fn show_message(&self, text: &str) {
        set_message(&self.message, text);
    }

    fn profile_clicked(&self, profile: &VpnProfileModel) {
        self.show_message("");
        self.close_confirm();
        let uuid = profile.uuid.clone();
        if profile.active && profile.external {
            self.confirm.set_title(&format!("Stop {}?", profile.name));
            self.list.show_form(&uuid, self.confirm.widget());
            *self.confirm_uuid.borrow_mut() = Some(uuid);
            self.confirm.focus_cancel();
        } else if profile.active {
            self.core.send(NetworkCommand::VpnDeactivate(uuid));
        } else {
            self.core.send(NetworkCommand::VpnActivate(uuid));
        }
    }

    fn close_confirm(&self) -> Option<String> {
        let uuid = self.confirm_uuid.borrow_mut().take()?;
        self.list.hide_form();
        Some(uuid)
    }
}

struct VpnRow {
    row: RowButton,
    profile: Rc<RefCell<Option<VpnProfileModel>>>,
}

impl VpnRow {
    fn new(panel: std::rc::Weak<VpnPanel>) -> Self {
        let row = RowButton::new();
        let profile: Rc<RefCell<Option<VpnProfileModel>>> = Rc::default();
        {
            let profile = Rc::clone(&profile);
            row.button.connect_clicked(move |_| {
                let profile = profile.borrow().clone();
                if let (Some(panel), Some(profile)) = (panel.upgrade(), profile) {
                    panel.profile_clicked(&profile);
                }
            });
        }
        Self { row, profile }
    }
}

impl Row for VpnRow {
    type Model = VpnProfileModel;

    fn key(profile: &VpnProfileModel) -> &str {
        &profile.uuid
    }

    fn widget(&self) -> gtk::Widget {
        self.row.button.clone().upcast()
    }

    fn update(&self, profile: &VpnProfileModel) {
        if self.profile.borrow().as_ref() == Some(profile) {
            return;
        }
        *self.profile.borrow_mut() = Some(profile.clone());
        self.row.update(
            &profile.name,
            profile.status(),
            profile.active,
            profile.active,
        );
        self.row
            .set_failed(!profile.active && profile.activation_failed.is_some());
        self.row.button.set_tooltip_text(
            (profile.active && profile.external).then_some(
                "This tunnel was started outside NetworkManager. Stopping it may require its system service.",
            ),
        );
    }
}

fn wifi_status(entry: &WifiEntry) -> String {
    let network = &entry.network;
    if let Some(state) = entry.state {
        state.label().to_string()
    } else if network.access_point_count > 1 {
        format!("{}% · {} APs", network.strength, network.access_point_count)
    } else {
        format!("{}%", network.strength)
    }
}

fn wired_status(device: &WiredDeviceModel) -> String {
    let mut status = device.status().to_string();
    if device.connected {
        if let Some(address) = &device.ip4_address {
            status.push_str(" · ");
            status.push_str(address);
        }
        if device.speed > 0 {
            status.push_str(&format!(" · {} Mb/s", device.speed));
        }
    } else if device.enabled && !device.carrier {
        status = "No cable".to_string();
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;
    use nosh_core::{SecurityType, WifiMode};

    fn network(security: SecurityType, saved: bool) -> AccessPointModel {
        AccessPointModel {
            has_saved_profile: saved,
            ..AccessPointModel::new(b"home", WifiMode::Infrastructure, security)
        }
    }

    #[test]
    fn a_refused_password_is_asked_for_again() {
        let saved = network(SecurityType::Wpa2Psk, true);
        assert_eq!(click_action(&saved, false), ClickAction::Connect);
        assert_eq!(click_action(&saved, true), ClickAction::AskPassword);

        let new = network(SecurityType::Wpa2Psk, false);
        assert_eq!(click_action(&new, false), ClickAction::AskPassword);
        let open = network(SecurityType::None, false);
        assert_eq!(click_action(&open, false), ClickAction::Connect);
    }

    #[test]
    fn an_enterprise_network_needs_a_profile() {
        let new = network(SecurityType::Wpa2Enterprise, false);
        assert!(matches!(click_action(&new, false), ClickAction::Explain(_)));
        // A password alone cannot repair its profile.
        let saved = network(SecurityType::Wpa2Enterprise, true);
        assert_eq!(click_action(&saved, true), ClickAction::Connect);
    }

    #[test]
    fn a_network_that_is_still_connecting_does_not_read_as_connected() {
        let mut entry = WifiEntry {
            network: network(SecurityType::Wpa2Psk, true),
            state: Some(DeviceState::NeedAuth),
        };
        assert_eq!(wifi_status(&entry), "Authenticating");
        entry.state = Some(DeviceState::Activated);
        assert_eq!(wifi_status(&entry), "Connected");
    }
}
