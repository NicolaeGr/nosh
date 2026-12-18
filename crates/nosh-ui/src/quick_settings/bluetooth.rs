//! The Bluetooth dropdown.
//!
//! Opening it shows the devices BlueZ knows, which needs no radio. A search
//! starts only from the button, or when there is no device to show yet.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use gtk::prelude::*;
use gtk4 as gtk;
use nosh_core::{
    BluetoothCommand, BluetoothDevice, BluetoothModel, Core, DeviceActivity, PairingPrompt,
    PairingRequest,
};

use super::dropdown::Dropdown;
use super::rows::{
    empty_state, icon_button, message_label, section, set_message, InlineForm, Row, RowButton,
    RowList,
};

pub struct BluetoothPanel {
    dropdown: Dropdown,
    switch: gtk::Switch,
    search: gtk::Button,
    known: RowList<DeviceRow>,
    known_empty: gtk::Label,
    nearby_section: gtk::Label,
    nearby: RowList<DeviceRow>,
    nearby_empty: gtk::Label,
    message: gtk::Label,
    forget: InlineForm,
    /// The device the forget question is about.
    forget_device: RefCell<Option<String>>,
    pairing: InlineForm,
    code: gtk::Label,
    code_entry: gtk::Entry,
    /// The prompt the pairing form shows.
    prompt: RefCell<Option<PairingPrompt>>,
    updating: Cell<bool>,
    model: RefCell<Rc<BluetoothModel>>,
    core: Rc<Core>,
}

impl BluetoothPanel {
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
        let title = gtk::Label::new(Some("Bluetooth"));
        title.add_css_class("NetworkTitle");
        title.set_xalign(0.0);
        title.set_hexpand(true);
        let switch = gtk::Switch::new();
        switch.add_css_class("NetworkSwitch");
        switch.set_valign(gtk::Align::Center);
        let search = icon_button("view-refresh-symbolic", "Search for devices");
        header.append(&title);
        header.append(&switch);
        header.append(&search);

        let known = RowList::new();
        let known_empty = empty_state("");
        let nearby_section = section("Nearby");
        let nearby = RowList::new();
        let nearby_empty = empty_state("Searching for devices");

        let list = gtk::Box::new(gtk::Orientation::Vertical, 1);
        list.add_css_class("NetworkList");
        list.append(&section("Devices"));
        list.append(&known_empty);
        list.append(known.widget());
        list.append(&nearby_section);
        list.append(&nearby_empty);
        list.append(nearby.widget());

        let scrolled = gtk::ScrolledWindow::new();
        scrolled.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scrolled.set_min_content_height(110);
        scrolled.set_max_content_height(340);
        scrolled.set_propagate_natural_height(true);
        scrolled.set_child(Some(&list));

        let forget = InlineForm::confirm("Using it again needs a new pairing.", "Forget");
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let code = gtk::Label::new(None);
        code.add_css_class("BluetoothCode");
        let code_entry = gtk::Entry::new();
        code_entry.set_placeholder_text(Some("Code"));
        code_entry.set_max_length(16);
        body.append(&code);
        body.append(&code_entry);
        let pairing = InlineForm::new(&body, "Pair", "suggested-action");
        pairing.widget().set_visible(false);

        let message = message_label();
        content.append(&header);
        // Above the list, where scrolling cannot hide the code.
        content.append(pairing.widget());
        content.append(&scrolled);
        content.append(&message);

        let dropdown = Dropdown::new(container, after, indicator);
        dropdown.set_child(&content);

        let panel = Rc::new(Self {
            dropdown,
            switch,
            search,
            known,
            known_empty,
            nearby_section,
            nearby,
            nearby_empty,
            message,
            forget,
            forget_device: RefCell::new(None),
            pairing,
            code,
            code_entry,
            prompt: RefCell::new(None),
            updating: Cell::new(false),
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

        let search = on(Self::search);
        self.search.connect_clicked(move |_| search());
        let switched = on(Self::switched);
        self.switch.connect_active_notify(move |_| switched());

        self.forget.connect_cancel(on(|panel| {
            panel.close_forget();
        }));
        self.forget.connect_accept(on(|panel| {
            if let Some(device) = panel.close_forget() {
                panel.core.send(BluetoothCommand::Forget(device));
            }
        }));

        self.pairing.connect_cancel(on(|panel| {
            if let Some(prompt) = panel.close_prompt() {
                panel
                    .core
                    .send(BluetoothCommand::CancelPairing(prompt.device));
            }
        }));
        self.pairing.connect_accept(on(Self::answer_prompt));
        let submit = on(Self::answer_prompt);
        self.code_entry.connect_activate(move |_| submit());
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
        self.core.send(BluetoothCommand::SetDetails(open));
        if !open {
            self.close_forget();
            self.close_prompt();
            return;
        }
        self.show_message("");
        let model = Rc::clone(&self.model.borrow());
        if model.powered && model.devices.is_empty() {
            self.core.send(BluetoothCommand::Scan);
        }
        self.show(&model);
    }

    /// Returns whether the adapter was switched on or off.
    pub fn render(self: &Rc<Self>, model: &BluetoothModel) -> bool {
        let model = Rc::new(model.clone());
        let previous = self.model.replace(Rc::clone(&model));

        self.updating.set(true);
        self.switch.set_active(model.powered);
        self.updating.set(false);

        if self.dropdown.is_open() {
            self.show(&model);
        }
        previous.powered != model.powered
    }

    fn show(self: &Rc<Self>, model: &BluetoothModel) {
        self.close_stale_forms(model);
        self.search.set_sensitive(model.powered && !model.scanning);

        let (known, nearby): (Vec<_>, Vec<_>) = model
            .devices
            .iter()
            .filter(|_| model.powered)
            .cloned()
            .partition(BluetoothDevice::is_known);
        let empty = if !model.powered {
            "Bluetooth is off"
        } else if known.is_empty() {
            "No paired devices"
        } else {
            ""
        };
        set_message(&self.known_empty, empty);
        self.nearby_section
            .set_visible(model.scanning || !nearby.is_empty());
        self.nearby_empty
            .set_visible(model.scanning && nearby.is_empty());

        let create = || DeviceRow::new(Rc::downgrade(self));
        self.known.update(&known, create);
        self.nearby.update(&nearby, create);
    }

    pub fn show_message(&self, text: &str) {
        set_message(&self.message, text);
    }

    pub fn show_prompt(&self, prompt: &PairingPrompt) {
        let model = Rc::clone(&self.model.borrow());
        let Some(device) = model.device(&prompt.device) else {
            return;
        };
        self.close_forget();
        self.close_prompt();

        let name = &device.name;
        let (title, code) = match &prompt.request {
            PairingRequest::Confirm(code) => (format!("Does {name} show this code?"), Some(code)),
            PairingRequest::Show(code) => {
                (format!("Type this code on {name}, then Enter"), Some(code))
            }
            PairingRequest::Enter => (format!("Enter the code of {name}"), None),
        };
        self.pairing.set_title(&title);
        self.code.set_text(code.map_or("", String::as_str));
        self.code.set_visible(code.is_some());
        self.code_entry.set_visible(code.is_none());
        self.pairing
            .set_accept_visible(!matches!(prompt.request, PairingRequest::Show(_)));

        self.pairing.widget().set_visible(true);
        *self.prompt.borrow_mut() = Some(prompt.clone());
        if code.is_none() {
            self.code_entry.grab_focus();
        } else {
            self.pairing.focus_cancel();
        }
    }

    fn search(&self) {
        self.show_message("");
        self.core.send(BluetoothCommand::Scan);
    }

    fn switched(&self) {
        if self.updating.get() {
            return;
        }
        self.show_message("");
        self.core
            .send(BluetoothCommand::SetPowered(self.switch.is_active()));
    }

    fn answer_prompt(&self) {
        let code = self.code_entry.text().trim().to_string();
        let asks_code = matches!(
            self.prompt.borrow().as_ref().map(|prompt| &prompt.request),
            Some(PairingRequest::Enter)
        );
        if asks_code && code.is_empty() {
            self.code_entry.grab_focus();
            return;
        }
        if self.close_prompt().is_some() {
            self.core.send(BluetoothCommand::AnswerPairing(code));
        }
    }

    fn device_clicked(&self, device: &BluetoothDevice) {
        self.show_message("");
        self.close_forget();
        if let Some(command) = click_command(device) {
            self.core.send(command);
        }
    }

    fn ask_forget(&self, device: &BluetoothDevice) {
        self.show_message("");
        self.close_forget();
        self.forget.set_title(&format!("Forget {}?", device.name));
        self.known.show_form(&device.id, self.forget.widget());
        *self.forget_device.borrow_mut() = Some(device.id.clone());
        self.forget.focus_cancel();
    }

    fn close_forget(&self) -> Option<String> {
        let device = self.forget_device.borrow_mut().take()?;
        self.known.hide_form();
        Some(device)
    }

    fn close_prompt(&self) -> Option<PairingPrompt> {
        let prompt = self.prompt.borrow_mut().take()?;
        self.pairing.widget().set_visible(false);
        self.code_entry.set_text("");
        Some(prompt)
    }

    /// The pairing ended, or the device is gone.
    fn close_stale_forms(&self, model: &BluetoothModel) {
        let pairing = |prompt: &PairingPrompt| {
            model
                .device(&prompt.device)
                .is_some_and(|device| device.activity == Some(DeviceActivity::Pairing))
        };
        let stale = self.prompt.borrow().as_ref().is_some_and(|p| !pairing(p));
        if stale {
            self.close_prompt();
        }
        let gone = self
            .forget_device
            .borrow()
            .as_ref()
            .is_some_and(|id| !model.powered || model.device(id).is_none());
        if gone {
            self.close_forget();
        }
    }
}

/// What a click on a device does. During a connection or a pairing it cancels.
fn click_command(device: &BluetoothDevice) -> Option<BluetoothCommand> {
    let id = device.id.clone();
    match device.activity {
        Some(DeviceActivity::Connecting) => Some(BluetoothCommand::Disconnect(id)),
        Some(DeviceActivity::Pairing) => Some(BluetoothCommand::CancelPairing(id)),
        Some(DeviceActivity::Disconnecting | DeviceActivity::Cancelling) => None,
        None if device.connected => Some(BluetoothCommand::Disconnect(id)),
        None if device.paired => Some(BluetoothCommand::Connect(id)),
        None => Some(BluetoothCommand::Pair(id)),
    }
}

struct DeviceRow {
    root: gtk::Box,
    icon: gtk::Image,
    row: RowButton,
    forget: gtk::Button,
    device: Rc<RefCell<Option<BluetoothDevice>>>,
}

impl DeviceRow {
    fn new(panel: Weak<BluetoothPanel>) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        let row = RowButton::new();
        let icon = gtk::Image::new();
        icon.add_css_class("BluetoothIcon");
        row.content.prepend(&icon);
        let forget = icon_button("user-trash-symbolic", "Forget this device");
        forget.set_valign(gtk::Align::Center);
        root.append(&row.button);
        root.append(&forget);

        let device: Rc<RefCell<Option<BluetoothDevice>>> = Rc::default();
        let on_click = |action: fn(&BluetoothPanel, &BluetoothDevice)| {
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
            .connect_clicked(on_click(BluetoothPanel::device_clicked));
        forget.connect_clicked(on_click(BluetoothPanel::ask_forget));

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
    type Model = BluetoothDevice;

    fn key(device: &BluetoothDevice) -> &str {
        &device.id
    }

    fn widget(&self) -> gtk::Widget {
        self.root.clone().upcast()
    }

    fn update(&self, device: &BluetoothDevice) {
        if self.device.borrow().as_ref() == Some(device) {
            return;
        }
        *self.device.borrow_mut() = Some(device.clone());
        self.icon.set_icon_name(Some(&device.icon_name));
        let connected = device.connected && device.activity.is_none();
        self.row
            .update(&device.name, &device.status(), device.connected, connected);
        self.forget
            .set_visible(device.paired && device.activity.is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_follows_the_state_of_the_device() {
        let mut device = BluetoothDevice {
            id: "id".to_string(),
            ..BluetoothDevice::default()
        };
        let id = || "id".to_string();
        assert_eq!(click_command(&device), Some(BluetoothCommand::Pair(id())));
        device.activity = Some(DeviceActivity::Pairing);
        assert_eq!(
            click_command(&device),
            Some(BluetoothCommand::CancelPairing(id()))
        );
        device.activity = None;
        device.paired = true;
        assert_eq!(
            click_command(&device),
            Some(BluetoothCommand::Connect(id()))
        );
        device.activity = Some(DeviceActivity::Connecting);
        assert_eq!(
            click_command(&device),
            Some(BluetoothCommand::Disconnect(id()))
        );
    }
}
