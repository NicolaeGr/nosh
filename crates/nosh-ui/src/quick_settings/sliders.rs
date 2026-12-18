//! Brightness, output, and input sliders with one open device list.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::prelude::*;
use gtk4 as gtk;
use nosh_core::{volume_icon, AudioEndpoint, AudioModel, BrightnessDevice, Core, EndpointKind};
use nosh_core::{AudioCommand, BrightnessCommand};

use super::level::LevelSlider;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dropdown {
    None,
    Audio,
    Microphone,
}

pub struct Sliders {
    root: gtk::Box,
    brightness: BrightnessRow,
    audio: SliderBlock,
    microphone: SliderBlock,
    open: Cell<Dropdown>,
}

impl Sliders {
    pub fn new(core: Rc<Core>) -> Rc<Self> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 10);
        root.add_css_class("QuickSettingsSliders");
        root.set_margin_bottom(10);

        let brightness = BrightnessRow::new(Rc::clone(&core));
        let audio = SliderBlock::new(
            EndpointKind::Sink,
            "Audio",
            "audio-volume-high-symbolic",
            Rc::clone(&core),
        );
        let microphone = SliderBlock::new(
            EndpointKind::Source,
            "Microphone",
            "audio-input-microphone-symbolic",
            core,
        );

        root.append(brightness.widget());
        root.append(audio.widget());
        root.append(microphone.widget());

        let sliders = Rc::new(Self {
            root,
            brightness,
            audio,
            microphone,
            open: Cell::new(Dropdown::None),
        });

        let weak = Rc::downgrade(&sliders);
        sliders.audio.connect_expand(move || {
            if let Some(sliders) = weak.upgrade() {
                sliders.toggle(Dropdown::Audio);
            }
        });
        let weak = Rc::downgrade(&sliders);
        sliders.microphone.connect_expand(move || {
            if let Some(sliders) = weak.upgrade() {
                sliders.toggle(Dropdown::Microphone);
            }
        });

        sliders
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn set_audio(&self, model: &AudioModel) {
        self.audio.render(model);
        self.microphone.render(model);
        self.close_empty_dropdown(EndpointKind::Sink, Dropdown::Audio, model);
        self.close_empty_dropdown(EndpointKind::Source, Dropdown::Microphone, model);
    }

    fn close_empty_dropdown(&self, kind: EndpointKind, target: Dropdown, model: &AudioModel) {
        if self.open.get() == target && model.endpoints(kind).is_empty() {
            self.set_open(Dropdown::None);
        }
    }

    pub fn set_brightness(&self, devices: &[BrightnessDevice]) {
        self.brightness.render(devices);
    }

    pub fn close_dropdowns(&self) {
        self.set_open(Dropdown::None);
    }

    fn toggle(&self, target: Dropdown) {
        let next = if self.open.get() == target {
            Dropdown::None
        } else {
            target
        };
        self.set_open(next);
    }

    fn set_open(&self, target: Dropdown) {
        self.open.set(target);
        self.audio.set_open(target == Dropdown::Audio);
        self.microphone.set_open(target == Dropdown::Microphone);
    }
}

struct BrightnessRow {
    root: gtk::Box,
    slider: LevelSlider,
}

impl BrightnessRow {
    fn new(core: Rc<Core>) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 9);
        root.add_css_class("SliderSimple");

        let icon = gtk::Image::from_icon_name("display-brightness-symbolic");
        icon.add_css_class("SliderIcon");

        let slider = LevelSlider::new(100.0, None, move |percent| {
            core.send(BrightnessCommand::Set(percent));
        });

        root.append(&icon);
        root.append(slider.scale());
        root.append(slider.value_label());

        Self { root, slider }
    }

    fn widget(&self) -> &gtk::Box {
        &self.root
    }

    fn render(&self, devices: &[BrightnessDevice]) {
        let Some(device) = master_device(devices) else {
            self.root.set_visible(false);
            return;
        };

        self.root.set_visible(true);
        self.slider
            .report(device.pending_percent.unwrap_or(device.percent));
        self.slider.scale().set_sensitive(device.available);
    }
}

struct SliderBlock {
    kind: EndpointKind,
    core: Rc<Core>,
    root: gtk::Box,
    /// The default device's name, or the block's name without one.
    title: gtk::Label,
    /// "Audio" or "Microphone".
    name: String,
    icon: gtk::Image,
    mute: gtk::Button,
    slider: LevelSlider,
    expand: gtk::Button,
    revealer: gtk::Revealer,
    list: gtk::Box,
    rows: RefCell<Vec<EndpointRow>>,
    row_ids: RefCell<Vec<u32>>,
}

impl SliderBlock {
    fn new(kind: EndpointKind, name: &str, icon: &str, core: Rc<Core>) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("SliderBlock");

        let head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        head.add_css_class("SliderBlockHead");
        head.set_margin_bottom(4);
        let label = gtk::Label::new(Some(name));
        label.add_css_class("SliderBlockName");
        label.set_xalign(0.0);
        label.set_hexpand(true);
        // A long device name must not widen the card.
        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        label.set_width_chars(1);
        let expand = gtk::Button::new();
        expand.add_css_class("SliderBlockExpand");
        expand.set_child(Some(&gtk::Image::from_icon_name("pan-down-symbolic")));
        expand.set_tooltip_text(Some(&format!("Show other {name} devices")));
        head.append(&label);
        head.append(&expand);

        let body = gtk::Box::new(gtk::Orientation::Horizontal, 9);
        body.add_css_class("SliderBlockBody");
        let icon = gtk::Image::from_icon_name(icon);
        icon.set_halign(gtk::Align::Center);
        icon.set_valign(gtk::Align::Center);
        let mute = gtk::Button::new();
        mute.add_css_class("SliderMute");
        mute.set_valign(gtk::Align::Center);
        mute.set_child(Some(&icon));
        mute.set_tooltip_text(Some("Mute"));
        let slider = {
            let core = Rc::clone(&core);
            volume_slider(kind, move |volume| {
                core.send(match kind {
                    EndpointKind::Sink => AudioCommand::SetVolume(volume),
                    EndpointKind::Source => AudioCommand::SetSourceVolume(volume),
                });
            })
        };
        body.append(&mute);
        body.append(slider.scale());
        body.append(slider.value_label());

        let list = gtk::Box::new(gtk::Orientation::Vertical, 9);
        list.add_css_class("SliderDropdown");
        let revealer = gtk::Revealer::new();
        revealer.set_transition_type(gtk::RevealerTransitionType::SlideDown);
        revealer.set_transition_duration(300);
        revealer.set_reveal_child(false);
        revealer.set_margin_top(6);
        revealer.set_child(Some(&list));

        root.append(&head);
        root.append(&body);
        root.append(&revealer);

        {
            let core = Rc::clone(&core);
            mute.connect_clicked(move |_| core.send(AudioCommand::ToggleMute(kind)));
        }

        Self {
            kind,
            core,
            root,
            title: label,
            name: name.to_string(),
            icon,
            mute,
            slider,
            expand,
            revealer,
            list,
            rows: RefCell::new(Vec::new()),
            row_ids: RefCell::new(Vec::new()),
        }
    }

    fn widget(&self) -> &gtk::Box {
        &self.root
    }

    fn connect_expand(&self, callback: impl Fn() + 'static) {
        self.expand.connect_clicked(move |_| callback());
    }

    fn set_open(&self, open: bool) {
        self.revealer.set_reveal_child(open);
        if open {
            self.expand.add_css_class("is-open");
        } else {
            self.expand.remove_css_class("is-open");
        }
    }

    fn render(&self, model: &AudioModel) {
        match model.default_for(self.kind) {
            Some(endpoint) => {
                let device = endpoint_name(endpoint);
                self.title.set_text(&device);
                self.title
                    .set_tooltip_text(Some(&format!("{}: {device}", self.name)));
                self.slider.scale().set_sensitive(true);
                self.mute.set_sensitive(true);
                self.mute
                    .set_tooltip_text(Some(if endpoint.muted { "Unmute" } else { "Mute" }));
                self.slider.report(endpoint.volume * 100.0);
                self.icon.set_icon_name(Some(volume_icon(
                    self.kind,
                    endpoint.volume,
                    endpoint.muted,
                )));
            }
            None => {
                self.title.set_text(&self.name);
                self.title.set_tooltip_text(None);
                self.slider.scale().set_sensitive(false);
                self.mute.set_sensitive(false);
                self.mute.set_tooltip_text(Some("Mute"));
                self.slider.clear();
                self.icon.set_icon_name(Some(match self.kind {
                    EndpointKind::Sink => "audio-volume-muted-symbolic",
                    EndpointKind::Source => "microphone-sensitivity-muted-symbolic",
                }));
            }
        }

        let endpoints = model.endpoints(self.kind);
        let ids: Vec<u32> = endpoints.iter().map(|endpoint| endpoint.id).collect();
        if *self.row_ids.borrow() != ids {
            while let Some(child) = self.list.first_child() {
                self.list.remove(&child);
            }
            let rows: Vec<EndpointRow> = endpoints
                .iter()
                .map(|endpoint| {
                    EndpointRow::new(
                        self.kind,
                        endpoint,
                        Rc::clone(&self.core),
                        self.list.clone(),
                    )
                })
                .collect();
            *self.rows.borrow_mut() = rows;
            *self.row_ids.borrow_mut() = ids;
        }

        for (row, endpoint) in self.rows.borrow().iter().zip(endpoints) {
            row.render(endpoint);
        }
        self.expand.set_sensitive(!endpoints.is_empty());
    }
}

struct EndpointRow {
    kind: EndpointKind,
    root: gtk::Box,
    icon: gtk::Image,
    mute: gtk::Button,
    muted: Rc<Cell<bool>>,
    slider: LevelSlider,
    default: gtk::Button,
}

impl EndpointRow {
    fn new(kind: EndpointKind, endpoint: &AudioEndpoint, core: Rc<Core>, parent: gtk::Box) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 3);
        root.add_css_class("EndpointRow");

        let head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        head.add_css_class("EndpointHead");
        let name = gtk::Label::new(Some(&endpoint_name(endpoint)));
        name.add_css_class("EndpointName");
        name.set_xalign(0.0);
        name.set_hexpand(true);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let default = gtk::Button::new();
        default.add_css_class("EndpointDefault");
        default.set_child(Some(&gtk::Image::from_icon_name("object-select-symbolic")));
        default.set_tooltip_text(Some("Set as default"));
        head.append(&name);
        head.append(&default);

        let body = gtk::Box::new(gtk::Orientation::Horizontal, 9);
        let icon = gtk::Image::from_icon_name(volume_icon(kind, endpoint.volume, endpoint.muted));
        icon.set_halign(gtk::Align::Center);
        icon.set_valign(gtk::Align::Center);
        let mute = gtk::Button::new();
        mute.add_css_class("SliderMute");
        mute.set_valign(gtk::Align::Center);
        mute.set_child(Some(&icon));
        mute.set_tooltip_text(Some("Mute"));
        let slider = {
            let core = Rc::clone(&core);
            let id = endpoint.id;
            volume_slider(kind, move |volume| {
                core.send(AudioCommand::SetEndpointVolume { kind, id, volume });
            })
        };
        body.append(&mute);
        body.append(slider.scale());
        body.append(slider.value_label());

        root.append(&head);
        root.append(&body);
        parent.append(&root);

        {
            let id = endpoint.id;
            let core = Rc::clone(&core);
            default.connect_clicked(move |_| {
                core.send(AudioCommand::SetDefault { kind, id });
            });
        }

        let muted = Rc::new(Cell::new(endpoint.muted));
        {
            let muted = Rc::clone(&muted);
            let core = Rc::clone(&core);
            let id = endpoint.id;
            mute.connect_clicked(move |_| {
                core.send(AudioCommand::SetEndpointMuted {
                    kind,
                    id,
                    muted: !muted.get(),
                });
            });
        }

        let row = Self {
            kind,
            root,
            icon,
            mute,
            muted,
            slider,
            default,
        };
        row.render(endpoint);
        row
    }

    fn render(&self, endpoint: &AudioEndpoint) {
        self.muted.set(endpoint.muted);
        self.icon.set_icon_name(Some(volume_icon(
            self.kind,
            endpoint.volume,
            endpoint.muted,
        )));
        self.mute
            .set_tooltip_text(Some(if endpoint.muted { "Unmute" } else { "Mute" }));
        self.slider.report(endpoint.volume * 100.0);
        if endpoint.is_default {
            self.root.add_css_class("is-default");
            self.default.add_css_class("is-default");
        } else {
            self.root.remove_css_class("is-default");
            self.default.remove_css_class("is-default");
        }
    }
}

fn endpoint_name(endpoint: &AudioEndpoint) -> String {
    if endpoint.description.is_empty() {
        endpoint.name.clone()
    } else {
        endpoint.description.clone()
    }
}

/// A slider for a volume, where 1.0 is 100 percent.
fn volume_slider(kind: EndpointKind, on_change: impl Fn(f64) + 'static) -> LevelSlider {
    LevelSlider::new(
        (kind.max_volume() * 100.0).round(),
        overamp_from(kind),
        move |percent| on_change(percent / 100.0),
    )
}

/// The first percentage that amplifies the signal. A microphone has none.
fn overamp_from(kind: EndpointKind) -> Option<f64> {
    (kind == EndpointKind::Sink).then_some(101.0)
}

/// The device that stands for all of them: the built-in panel, or else the
/// first one that works.
pub(crate) fn master_device(devices: &[BrightnessDevice]) -> Option<&BrightnessDevice> {
    devices
        .iter()
        .find(|device| device.available && device.kind.is_internal())
        .or_else(|| devices.iter().find(|device| device.available))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nosh_core::{MAX_SOURCE_VOLUME, MAX_VOLUME};

    #[test]
    fn endpoint_names_prefer_the_description() {
        let mut endpoint = AudioEndpoint {
            id: 1,
            name: "alsa_output.pci".to_string(),
            description: "Laptop Speakers".to_string(),
            volume: 0.5,
            muted: false,
            icon_name: String::new(),
            is_default: false,
        };
        assert_eq!(endpoint_name(&endpoint), "Laptop Speakers");

        endpoint.description.clear();
        assert_eq!(endpoint_name(&endpoint), "alsa_output.pci");
    }

    #[test]
    fn device_limits_match_the_audio_rules() {
        assert_eq!((MAX_VOLUME * 100.0).round(), 150.0);
        assert_eq!((MAX_SOURCE_VOLUME * 100.0).round(), 100.0);
    }

    #[test]
    fn only_outputs_overamplify() {
        assert_eq!(overamp_from(EndpointKind::Sink), Some(101.0));
        assert_eq!(overamp_from(EndpointKind::Source), None);
    }
}
