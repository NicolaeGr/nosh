//! The bar Bluetooth icon, shown while a device is connected.

use gtk::prelude::*;
use gtk4 as gtk;
use nosh_core::BluetoothModel;

pub struct Bluetooth {
    button: gtk::Button,
    icon: gtk::Image,
}

impl Bluetooth {
    pub fn new() -> Self {
        let (button, icon) = super::icon_button();
        button.set_visible(false);

        Self { button, icon }
    }

    pub fn widget(&self) -> &gtk::Button {
        &self.button
    }

    pub fn render(&self, model: &BluetoothModel) {
        let devices: Vec<String> = model
            .connected()
            .map(|device| match device.battery {
                Some(battery) => format!("{} · {battery}%", device.name),
                None => device.name.clone(),
            })
            .collect();
        self.button.set_visible(!devices.is_empty());
        if devices.is_empty() {
            return;
        }

        self.icon.set_icon_name(Some(model.icon_name()));
        self.button.set_tooltip_text(Some(&devices.join("\n")));
    }
}
