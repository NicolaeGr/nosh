//! The bar KDE Connect icon, shown while a paired device is connected.

use gtk::prelude::*;
use gtk4 as gtk;
use nosh_core::KdeConnectModel;

pub struct KdeConnect {
    button: gtk::Button,
    icon: gtk::Image,
}

impl KdeConnect {
    pub fn new() -> Self {
        let (button, icon) = super::icon_button();
        button.set_visible(false);

        Self { button, icon }
    }

    pub fn widget(&self) -> &gtk::Button {
        &self.button
    }

    pub fn render(&self, model: &KdeConnectModel) {
        let mut connected = model.connected().peekable();
        let Some(first) = connected.peek() else {
            self.button.set_visible(false);
            return;
        };
        self.icon.set_icon_name(Some(first.kind.icon_name()));
        let lines: Vec<String> = connected.map(|device| device.tooltip()).collect();
        self.button.set_tooltip_text(Some(&lines.join("\n")));
        self.button.set_visible(true);
    }
}
