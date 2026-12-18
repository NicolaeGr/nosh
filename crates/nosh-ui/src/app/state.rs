//! The shell's copy of the core's state, folded from core events.
//!
//! Nothing here touches GTK. Each `apply_*` method folds one service's event
//! into its model and reports what changed; the UI then pushes the changed
//! model to its windows.

use std::collections::HashMap;

use nosh_core::{
    volume_icon, AudioEndpoint, AudioEvent, AudioModel, BatteryEvent, BatteryModel, BluetoothEvent,
    BluetoothModel, BrightnessDevice, BrightnessDeviceId, BrightnessEvent, ChangeOrigin,
    EndpointKind, IdleInhibitEvent, IdleInhibitState, KdeConnectEvent, KdeConnectModel, MediaEvent,
    MediaModel, NetworkEvent, NetworkModel, PowerProfilesEvent, PowerProfilesModel, SystemStats,
    SystemStatsEvent, TrayEvent, TrayItemModel, TrayMenu, WorkspaceEvent, WorkspaceSnapshot,
};

use crate::quick_settings::master_device;

/// Everything the bar, the quick settings and the centre panel draw from.
#[derive(Debug, Default)]
pub(super) struct ShellState {
    pub(super) workspaces: WorkspaceSnapshot,
    pub(super) stats: SystemStats,
    pub(super) audio: AudioModel,
    pub(super) battery: BatteryModel,
    pub(super) idle_inhibit: IdleInhibitState,
    pub(super) power_profiles: Option<PowerProfilesModel>,
    pub(super) network: NetworkModel,
    pub(super) bluetooth: BluetoothModel,
    pub(super) kdeconnect: KdeConnectModel,
    pub(super) brightness: Vec<BrightnessDevice>,
    pub(super) tray: Vec<TrayItemModel>,
    pub(super) tray_menus: HashMap<String, TrayMenu>,
    pub(super) media: MediaModel,
}

/// One part of [`ShellState`], for redrawing only what changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Domain {
    Workspaces,
    Stats,
    Audio,
    Battery,
    IdleInhibit,
    PowerProfiles,
    Network,
    Bluetooth,
    KdeConnect,
    Brightness,
    Tray,
    Media,
}

/// A change the user made, shown in the floating indicator.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum IndicatorChange {
    Audio {
        kind: EndpointKind,
        volume: f64,
        muted: bool,
    },
    Brightness(f64),
}

/// What an `apply_*` method changed.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Update {
    /// The part to redraw, if any.
    pub(super) redraw: Option<Domain>,
    pub(super) indicator: Option<IndicatorChange>,
}

impl Update {
    fn redraw(domain: Domain) -> Self {
        Self {
            redraw: Some(domain),
            indicator: None,
        }
    }

    fn none() -> Self {
        Self::default()
    }
}

impl ShellState {
    pub(super) fn apply_stats(&mut self, event: SystemStatsEvent) -> Update {
        let SystemStatsEvent::Changed(stats) = event;
        self.stats = stats;
        Update::redraw(Domain::Stats)
    }

    pub(super) fn apply_workspaces(&mut self, event: WorkspaceEvent) -> Update {
        let snapshot = &mut self.workspaces;
        match event {
            WorkspaceEvent::Snapshot { state, .. } => *snapshot = state,
            WorkspaceEvent::FocusedChanged { workspace } => {
                for item in &mut snapshot.workspaces {
                    item.focused = workspace.as_deref() == Some(item.id.as_str());
                }
                // The focused workspace is now the one its monitor shows.
                let connector = workspace
                    .as_deref()
                    .and_then(|id| snapshot.workspace(id))
                    .and_then(|item| item.monitor.clone());
                if let Some(connector) = connector {
                    for monitor in &mut snapshot.monitors {
                        monitor.focused = monitor.connector == connector;
                        if monitor.focused {
                            monitor.active_workspace = workspace.clone();
                        }
                    }
                }
                snapshot.focused_workspace = workspace;
            }
            WorkspaceEvent::UrgentChanged { workspace, urgent } => {
                if let Some(item) = snapshot
                    .workspaces
                    .iter_mut()
                    .find(|item| item.id == workspace)
                {
                    item.urgent = urgent;
                }
            }
            WorkspaceEvent::Unavailable => *snapshot = WorkspaceSnapshot::default(),
            WorkspaceEvent::BackendChanged { .. } => return Update::none(),
        }
        Update::redraw(Domain::Workspaces)
    }

    pub(super) fn apply_audio(&mut self, event: AudioEvent) -> Update {
        let model = &mut self.audio;
        let mut indicator = None;
        match event {
            AudioEvent::Snapshot(snapshot) => *model = snapshot,
            AudioEvent::VolumeChanged {
                kind,
                id,
                volume,
                origin,
                ..
            } => {
                update_endpoint(model, kind, id, |endpoint| {
                    endpoint.volume = volume;
                    endpoint.icon_name =
                        volume_icon(kind, endpoint.volume, endpoint.muted).to_string();
                });
                if origin == ChangeOrigin::User {
                    let muted = model.endpoint(kind, id).is_some_and(|item| item.muted);
                    indicator = Some(IndicatorChange::Audio {
                        kind,
                        volume,
                        muted,
                    });
                }
            }
            AudioEvent::MuteChanged {
                kind,
                id,
                muted,
                origin,
            } => {
                update_endpoint(model, kind, id, |endpoint| {
                    endpoint.muted = muted;
                    endpoint.icon_name =
                        volume_icon(kind, endpoint.volume, endpoint.muted).to_string();
                });
                if origin == ChangeOrigin::User {
                    let volume = model.endpoint(kind, id).map_or(0.0, |item| item.volume);
                    indicator = Some(IndicatorChange::Audio {
                        kind,
                        volume,
                        muted,
                    });
                }
            }
            AudioEvent::DefaultChanged { kind, endpoint } => match kind {
                EndpointKind::Sink => {
                    for sink in &mut model.sinks {
                        sink.is_default = sink.id == endpoint.id;
                    }
                    model.default_sink = Some(endpoint);
                }
                EndpointKind::Source => {
                    for source in &mut model.sources {
                        source.is_default = source.id == endpoint.id;
                    }
                    model.default_source = Some(endpoint);
                }
            },
            AudioEvent::Unavailable => *model = AudioModel::default(),
            AudioEvent::WriteFailed(_)
            | AudioEvent::ReadFailed(_)
            | AudioEvent::BackendChanged { .. } => return Update::none(),
        }
        Update {
            redraw: Some(Domain::Audio),
            indicator,
        }
    }

    pub(super) fn apply_brightness(&mut self, event: BrightnessEvent) -> Update {
        let mut indicator = None;
        match event {
            BrightnessEvent::Snapshot(devices) => self.brightness = devices,
            BrightnessEvent::DeviceChanged {
                device,
                percent,
                origin,
                ..
            } => {
                if let Some(entry) = self.brightness.iter_mut().find(|entry| entry.id == device) {
                    // A newer value may already be waiting behind this write, so
                    // `pending_percent` stays until the snapshot that follows.
                    entry.percent = percent;
                }
                if origin == ChangeOrigin::User && self.indicates(&device) {
                    indicator = Some(IndicatorChange::Brightness(percent));
                }
            }
            BrightnessEvent::Pending { device, target } => {
                if let Some(entry) = self.brightness.iter_mut().find(|entry| entry.id == device) {
                    entry.pending_percent = Some(target);
                }
            }
            BrightnessEvent::Restored => return Update::none(),
            BrightnessEvent::Unavailable => self.brightness.clear(),
        }
        Update {
            redraw: Some(Domain::Brightness),
            indicator,
        }
    }

    /// Whether the indicator follows this device. One key press changes every
    /// display, each at its own level and speed, so it shows only the one on
    /// the focused monitor, or else the one the quick settings show.
    fn indicates(&self, device: &BrightnessDeviceId) -> bool {
        let focused = self.focused_connector();
        self.brightness
            .iter()
            .find(|entry| {
                entry.available && entry.connector.is_some() && entry.connector == focused
            })
            .or_else(|| master_device(&self.brightness))
            .is_some_and(|shown| shown.id == *device)
    }

    pub(super) fn apply_battery(&mut self, event: BatteryEvent) -> Update {
        self.battery = match event {
            BatteryEvent::Snapshot(model) | BatteryEvent::Changed(model) => model,
            BatteryEvent::Unavailable => BatteryModel::default(),
        };
        Update::redraw(Domain::Battery)
    }

    pub(super) fn apply_idle_inhibit(&mut self, event: IdleInhibitEvent) -> Update {
        match event {
            IdleInhibitEvent::Snapshot { available, active } => {
                self.idle_inhibit = IdleInhibitState::new(available, active);
            }
            IdleInhibitEvent::Changed { active } => self.idle_inhibit.active = active,
            IdleInhibitEvent::Unavailable => self.idle_inhibit = IdleInhibitState::default(),
        }
        Update::redraw(Domain::IdleInhibit)
    }

    pub(super) fn apply_power_profiles(&mut self, event: PowerProfilesEvent) -> Update {
        self.power_profiles = match event {
            PowerProfilesEvent::Snapshot(model) | PowerProfilesEvent::Changed(model) => Some(model),
            PowerProfilesEvent::Unavailable => None,
        };
        Update::redraw(Domain::PowerProfiles)
    }

    /// A failed operation goes to the quick settings, not to the model.
    pub(super) fn apply_network(&mut self, event: NetworkEvent) -> Update {
        match event {
            NetworkEvent::Snapshot(model) | NetworkEvent::Changed(model) => self.network = model,
            NetworkEvent::Unavailable => self.network = NetworkModel::default(),
            NetworkEvent::OperationFailed(_)
            | NetworkEvent::ActivationFailed(_)
            | NetworkEvent::ScanStarted
            | NetworkEvent::ScanFinished => return Update::none(),
        }
        Update::redraw(Domain::Network)
    }

    /// Prompts and failures go to the quick settings, not to the model.
    pub(super) fn apply_bluetooth(&mut self, event: BluetoothEvent) -> Update {
        match event {
            BluetoothEvent::Snapshot(model) | BluetoothEvent::Changed(model) => {
                self.bluetooth = model;
            }
            BluetoothEvent::Unavailable => self.bluetooth = BluetoothModel::default(),
            BluetoothEvent::PairingRequested(_) | BluetoothEvent::OperationFailed(_) => {
                return Update::none();
            }
        }
        Update::redraw(Domain::Bluetooth)
    }

    /// Opened files and failures go to the UI, not to the model.
    pub(super) fn apply_kdeconnect(&mut self, event: KdeConnectEvent) -> Update {
        match event {
            KdeConnectEvent::Snapshot(model) | KdeConnectEvent::Changed(model) => {
                self.kdeconnect = model;
            }
            KdeConnectEvent::FilesReady(_) | KdeConnectEvent::OperationFailed(_) => {
                return Update::none();
            }
        }
        Update::redraw(Domain::KdeConnect)
    }

    pub(super) fn apply_tray(&mut self, event: TrayEvent) -> Update {
        match event {
            TrayEvent::Snapshot(items) => {
                self.tray_menus
                    .retain(|item_id, _| items.iter().any(|item| &item.item_id == item_id));
                self.tray = items;
            }
            TrayEvent::ItemAdded { item, menu } => {
                let item_id = item.item_id.clone();
                self.upsert_tray_item(item);
                self.set_tray_menu(item_id, menu);
            }
            TrayEvent::ItemUpdated { item } => self.upsert_tray_item(item),
            TrayEvent::ItemRemoved { item_id } => {
                self.tray.retain(|item| item.item_id != item_id);
                self.tray_menus.remove(&item_id);
            }
            TrayEvent::MenuUpdated { item_id, menu } => self.set_tray_menu(item_id, menu),
            TrayEvent::BackendChanged { .. } => return Update::none(),
            TrayEvent::Unavailable => {
                self.tray.clear();
                self.tray_menus.clear();
            }
        }
        Update::redraw(Domain::Tray)
    }

    fn upsert_tray_item(&mut self, item: TrayItemModel) {
        match self
            .tray
            .iter_mut()
            .find(|existing| existing.item_id == item.item_id)
        {
            Some(existing) => *existing = item,
            None => self.tray.push(item),
        }
    }

    fn set_tray_menu(&mut self, item_id: String, menu: Option<TrayMenu>) {
        match menu {
            // A menu for an item that is not shown would never be dropped.
            Some(_) if !self.tray.iter().any(|item| item.item_id == item_id) => {}
            Some(menu) => {
                self.tray_menus.insert(item_id, menu);
            }
            None => {
                self.tray_menus.remove(&item_id);
            }
        }
    }

    pub(super) fn apply_media(&mut self, event: MediaEvent) -> Update {
        match event {
            MediaEvent::Snapshot(model) | MediaEvent::Changed(model) => self.media = model,
            MediaEvent::Unavailable => self.media = MediaModel::default(),
            MediaEvent::WriteFailed(_) => return Update::none(),
        }
        Update::redraw(Domain::Media)
    }

    /// The connector of the monitor showing the focused workspace, or of the
    /// focused monitor.
    pub(super) fn focused_connector(&self) -> Option<String> {
        let snapshot = &self.workspaces;
        snapshot
            .focused_workspace
            .as_ref()
            .and_then(|id| snapshot.workspace(id))
            .and_then(|workspace| workspace.monitor.clone())
            .or_else(|| {
                snapshot
                    .monitors
                    .iter()
                    .find(|monitor| monitor.focused)
                    .map(|monitor| monitor.connector.clone())
            })
    }
}

/// Updates the endpoint in its list and, when it is the default, the default
/// copy too.
fn update_endpoint(
    model: &mut AudioModel,
    kind: EndpointKind,
    id: u32,
    update: impl Fn(&mut AudioEndpoint),
) {
    let endpoints = match kind {
        EndpointKind::Sink => &mut model.sinks,
        EndpointKind::Source => &mut model.sources,
    };

    if let Some(endpoint) = endpoints.iter_mut().find(|endpoint| endpoint.id == id) {
        update(endpoint);
    }

    if let Some(endpoint) = model
        .default_for_mut(kind)
        .filter(|endpoint| endpoint.id == id)
    {
        update(endpoint);
    }
}

#[cfg(test)]
mod tests {
    use nosh_core::{BrightnessKind, WorkspaceModel, WorkspaceMonitor};

    use super::*;

    fn workspace(id: &str, monitor: &str) -> WorkspaceModel {
        WorkspaceModel {
            id: id.to_string(),
            name: id.to_string(),
            monitor: Some(monitor.to_string()),
            focused: false,
            urgent: false,
        }
    }

    fn monitor(connector: &str, focused: bool) -> WorkspaceMonitor {
        WorkspaceMonitor {
            id: 0,
            connector: connector.to_string(),
            focused,
            active_workspace: None,
        }
    }

    fn sink(id: u32, volume: f64) -> AudioEndpoint {
        AudioEndpoint {
            id,
            name: format!("sink-{id}"),
            description: String::new(),
            volume,
            muted: false,
            icon_name: String::new(),
            is_default: true,
        }
    }

    fn with_sink(volume: f64) -> ShellState {
        let mut state = ShellState::default();
        state.audio.sinks.push(sink(1, volume));
        state.audio.default_sink = Some(sink(1, volume));
        state
    }

    #[test]
    fn a_menu_for_an_item_that_is_not_shown_is_dropped() {
        let mut state = ShellState::default();
        state.apply_tray(TrayEvent::MenuUpdated {
            item_id: "gone".to_string(),
            menu: Some(TrayMenu::default()),
        });
        assert!(state.tray_menus.is_empty());
    }

    #[test]
    fn focus_makes_the_workspace_its_monitors_active_one() {
        let mut state = ShellState::default();
        state.workspaces.workspaces = vec![workspace("1", "DP-1"), workspace("2", "DP-2")];
        state.workspaces.monitors = vec![monitor("DP-1", true), monitor("DP-2", false)];
        state.workspaces.monitors[0].active_workspace = Some("1".to_string());

        state.apply_workspaces(WorkspaceEvent::FocusedChanged {
            workspace: Some("2".to_string()),
        });

        let monitors = &state.workspaces.monitors;
        assert_eq!(monitors[0].active_workspace.as_deref(), Some("1"));
        assert!(!monitors[0].focused);
        assert_eq!(monitors[1].active_workspace.as_deref(), Some("2"));
        assert!(monitors[1].focused);
    }

    fn display(name: &str, kind: BrightnessKind, connector: Option<&str>) -> BrightnessDevice {
        BrightnessDevice {
            id: BrightnessDeviceId::Named(name.to_string()),
            kind,
            name: name.to_string(),
            connector: connector.map(str::to_string),
            percent: 50.0,
            pending_percent: None,
            available: true,
            raw: None,
            max_raw: None,
            ddc_bus: None,
            backend: None,
        }
    }

    #[test]
    fn the_brightness_indicator_follows_one_display() {
        let mut state = ShellState {
            brightness: vec![
                display("monitor", BrightnessKind::ExternalCommand, Some("DP-1")),
                display("panel", BrightnessKind::Internal, None),
            ],
            ..Default::default()
        };
        let shown = |state: &mut ShellState, name: &str| {
            let update = state.apply_brightness(BrightnessEvent::DeviceChanged {
                device: BrightnessDeviceId::Named(name.to_string()),
                percent: 60.0,
                old: 50.0,
                origin: ChangeOrigin::User,
            });
            update.indicator.is_some()
        };

        assert!(shown(&mut state, "panel"));
        assert!(!shown(&mut state, "monitor"));

        state.workspaces.workspaces = vec![workspace("1", "DP-1")];
        state.workspaces.focused_workspace = Some("1".to_string());
        assert!(!shown(&mut state, "panel"));
        assert!(shown(&mut state, "monitor"));
    }

    #[test]
    fn a_finished_brightness_write_keeps_the_newer_pending_value() {
        let mut device = display("panel", BrightnessKind::Internal, None);
        device.pending_percent = Some(80.0);
        let id = device.id.clone();
        let mut state = ShellState {
            brightness: vec![device],
            ..Default::default()
        };
        state.apply_brightness(BrightnessEvent::DeviceChanged {
            device: id,
            percent: 60.0,
            old: 50.0,
            origin: ChangeOrigin::User,
        });
        assert_eq!(state.brightness[0].percent, 60.0);
        assert_eq!(state.brightness[0].pending_percent, Some(80.0));
    }

    #[test]
    fn focus_moves_to_the_named_workspace() {
        let mut state = ShellState::default();
        state.workspaces.workspaces = vec![workspace("1", "DP-1"), workspace("2", "DP-2")];

        let update = state.apply_workspaces(WorkspaceEvent::FocusedChanged {
            workspace: Some("2".to_string()),
        });

        assert_eq!(update.redraw, Some(Domain::Workspaces));
        assert_eq!(state.workspaces.focused_workspace.as_deref(), Some("2"));
        let focused: Vec<bool> = state
            .workspaces
            .workspaces
            .iter()
            .map(|w| w.focused)
            .collect();
        assert_eq!(focused, [false, true]);
    }

    #[test]
    fn a_backend_change_redraws_nothing() {
        let mut state = ShellState::default();
        let update = state.apply_workspaces(WorkspaceEvent::BackendChanged {
            backend: "hyprland",
        });
        assert_eq!(update, Update::none());
    }

    #[test]
    fn a_volume_the_user_set_updates_both_copies_and_shows_the_indicator() {
        let mut state = with_sink(0.2);

        let update = state.apply_audio(AudioEvent::VolumeChanged {
            kind: EndpointKind::Sink,
            id: 1,
            volume: 0.5,
            old: 0.2,
            origin: ChangeOrigin::User,
        });

        assert_eq!(state.audio.sinks[0].volume, 0.5);
        assert_eq!(state.audio.default_sink.as_ref().unwrap().volume, 0.5);
        assert_eq!(update.redraw, Some(Domain::Audio));
        assert_eq!(
            update.indicator,
            Some(IndicatorChange::Audio {
                kind: EndpointKind::Sink,
                volume: 0.5,
                muted: false,
            })
        );
    }

    #[test]
    fn an_outside_volume_change_shows_no_indicator() {
        let mut state = with_sink(0.2);

        let update = state.apply_audio(AudioEvent::VolumeChanged {
            kind: EndpointKind::Sink,
            id: 1,
            volume: 0.5,
            old: 0.2,
            origin: ChangeOrigin::External,
        });

        assert_eq!(update.redraw, Some(Domain::Audio));
        assert_eq!(update.indicator, None);
    }

    #[test]
    fn a_mute_keeps_the_endpoint_volume_in_the_indicator() {
        let mut state = with_sink(0.7);

        let update = state.apply_audio(AudioEvent::MuteChanged {
            kind: EndpointKind::Sink,
            id: 1,
            muted: true,
            origin: ChangeOrigin::User,
        });

        assert!(state.audio.default_sink.as_ref().unwrap().muted);
        assert_eq!(
            update.indicator,
            Some(IndicatorChange::Audio {
                kind: EndpointKind::Sink,
                volume: 0.7,
                muted: true,
            })
        );
    }

    #[test]
    fn scan_progress_redraws_nothing() {
        let mut state = ShellState::default();
        assert_eq!(
            state.apply_network(NetworkEvent::ScanStarted),
            Update::none()
        );
        assert_eq!(
            state.apply_network(NetworkEvent::ScanFinished),
            Update::none()
        );
    }

    #[test]
    fn an_unavailable_service_resets_its_model() {
        let mut state = ShellState {
            idle_inhibit: IdleInhibitState::new(true, true),
            ..ShellState::default()
        };

        let update = state.apply_idle_inhibit(IdleInhibitEvent::Unavailable);

        assert_eq!(state.idle_inhibit, IdleInhibitState::default());
        assert_eq!(update.redraw, Some(Domain::IdleInhibit));
    }

    #[test]
    fn the_focused_workspace_names_the_active_monitor() {
        let mut state = ShellState::default();
        state.workspaces.workspaces = vec![workspace("1", "DP-1"), workspace("2", "DP-2")];
        state.workspaces.monitors = vec![monitor("DP-1", true), monitor("DP-2", false)];
        state.workspaces.focused_workspace = Some("2".to_string());

        assert_eq!(state.focused_connector().as_deref(), Some("DP-2"));
    }

    #[test]
    fn without_a_focused_workspace_the_focused_monitor_is_used() {
        let mut state = ShellState::default();
        state.workspaces.monitors = vec![monitor("DP-1", false), monitor("DP-2", true)];

        assert_eq!(state.focused_connector().as_deref(), Some("DP-2"));
    }
}
