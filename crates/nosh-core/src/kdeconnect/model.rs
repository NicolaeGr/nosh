#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DaemonState {
    #[default]
    Missing,
    Stopped,
    Starting,
    Running,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeviceKind {
    Phone,
    Tablet,
    Tv,
    Desktop,
    Laptop,
    #[default]
    Unknown,
}

impl DeviceKind {
    pub fn from_type(name: &str) -> Self {
        match name {
            "phone" | "smartphone" => Self::Phone,
            "tablet" => Self::Tablet,
            "tv" => Self::Tv,
            "desktop" => Self::Desktop,
            "laptop" => Self::Laptop,
            _ => Self::Unknown,
        }
    }

    pub fn icon_name(self) -> &'static str {
        match self {
            Self::Phone | Self::Unknown => "phone-symbolic",
            Self::Tablet => "input-tablet-symbolic",
            Self::Tv => "video-display-symbolic",
            Self::Desktop | Self::Laptop => "computer-symbolic",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PairState {
    #[default]
    NotPaired,
    Requested,
    RequestedByPeer,
    Paired,
}

impl PairState {
    pub fn from_index(index: i32) -> Self {
        match index {
            1 => Self::Requested,
            2 => Self::RequestedByPeer,
            3 => Self::Paired,
            _ => Self::NotPaired,
        }
    }

    pub fn is_pending(self) -> bool {
        matches!(self, Self::Requested | Self::RequestedByPeer)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    Network,
    Bluetooth,
}

impl LinkKind {
    /// From the `activeProviderNames` property. The network link wins when a
    /// device has both, since the daemon prefers it too.
    pub fn from_providers<S: AsRef<str>>(providers: &[S]) -> Option<Self> {
        let has = |name: &str| providers.iter().any(|provider| provider.as_ref() == name);
        if has("LanLinkProvider") {
            Some(Self::Network)
        } else if has("BluetoothLinkProvider") {
            Some(Self::Bluetooth)
        } else {
            None
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Network => "Wi-Fi",
            Self::Bluetooth => "Bluetooth",
        }
    }

    pub fn icon_name(self) -> &'static str {
        match self {
            Self::Network => "network-wireless-symbolic",
            Self::Bluetooth => "bluetooth-active-symbolic",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceBattery {
    pub charge: u8,
    pub charging: bool,
}

impl DeviceBattery {
    /// Charge below zero means the device has no battery.
    pub fn from_report(charge: i32, charging: bool) -> Option<Self> {
        let charge = u8::try_from(charge).ok()?.min(100);
        Some(Self { charge, charging })
    }

    pub fn icon_name(self) -> String {
        let level = (u32::from(self.charge) + 5) / 10 * 10;
        let suffix = if self.charging { "-charging" } else { "" };
        format!("battery-level-{level}{suffix}-symbolic")
    }

    pub fn label(self) -> String {
        if self.charging {
            format!("{}% · Charging", self.charge)
        } else {
            format!("{}%", self.charge)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cellular {
    pub network: String,
    pub strength: Option<u8>,
}

impl Cellular {
    pub fn from_report(network: &str, strength: i32) -> Option<Self> {
        let network = network.trim();
        if network.is_empty() || network.eq_ignore_ascii_case("unknown") {
            return None;
        }
        Some(Self {
            network: network.to_string(),
            strength: u8::try_from(strength).ok().map(|strength| strength.min(4)),
        })
    }

    pub fn icon_name(&self) -> &'static str {
        match self.strength {
            None | Some(0) => "network-cellular-signal-none-symbolic",
            Some(1) => "network-cellular-signal-weak-symbolic",
            Some(2) => "network-cellular-signal-ok-symbolic",
            Some(3) => "network-cellular-signal-good-symbolic",
            Some(_) => "network-cellular-signal-excellent-symbolic",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plugin {
    Notifications,
    SendNotifications,
}

impl Plugin {
    pub const ALL: [Self; 2] = [Self::Notifications, Self::SendNotifications];

    pub fn id(self) -> &'static str {
        match self {
            Self::Notifications => "kdeconnect_notifications",
            Self::SendNotifications => "kdeconnect_sendnotifications",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Notifications => "Show its notifications here",
            Self::SendNotifications => "Send notifications to it",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KdeConnectDevice {
    pub id: String,
    pub name: String,
    pub kind: DeviceKind,
    pub reachable: bool,
    pub pair_state: PairState,
    pub verification_key: String,
    pub link: Option<LinkKind>,
    pub battery: Option<DeviceBattery>,
    pub cellular: Option<Cellular>,
    pub can_ring: bool,
    pub can_send_clipboard: bool,
    pub can_browse: bool,
    pub notifications: Option<bool>,
    pub send_notifications: Option<bool>,
    pub mounting: bool,
}

impl KdeConnectDevice {
    pub fn is_paired(&self) -> bool {
        self.pair_state == PairState::Paired
    }

    pub fn is_connected(&self) -> bool {
        self.is_paired() && self.reachable
    }

    pub fn plugin(&self, plugin: Plugin) -> Option<bool> {
        match plugin {
            Plugin::Notifications => self.notifications,
            Plugin::SendNotifications => self.send_notifications,
        }
    }

    pub fn status(&self) -> String {
        if self.mounting {
            return "Opening files".to_string();
        }
        match self.pair_state {
            PairState::Requested => "Waiting for the device".to_string(),
            PairState::RequestedByPeer => "Wants to pair".to_string(),
            PairState::NotPaired => String::new(),
            PairState::Paired if !self.reachable => "Not connected".to_string(),
            PairState::Paired => match self.battery {
                Some(battery) => format!("Connected · {}%", battery.charge),
                None => "Connected".to_string(),
            },
        }
    }

    pub fn tooltip(&self) -> String {
        match self.battery {
            Some(battery) => format!("{} · {}", self.name, battery.label()),
            None => self.name.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KdeConnectModel {
    pub daemon: DaemonState,
    pub devices: Vec<KdeConnectDevice>,
}

impl KdeConnectModel {
    pub fn is_running(&self) -> bool {
        self.daemon == DaemonState::Running
    }

    pub fn device(&self, id: &str) -> Option<&KdeConnectDevice> {
        self.devices.iter().find(|device| device.id == id)
    }

    pub fn connected(&self) -> impl Iterator<Item = &KdeConnectDevice> {
        self.devices.iter().filter(|device| device.is_connected())
    }

    pub fn summary(&self) -> String {
        match self.daemon {
            DaemonState::Missing => return "Not installed".to_string(),
            DaemonState::Stopped => return "Not running".to_string(),
            DaemonState::Starting => return "Starting".to_string(),
            DaemonState::Running => {}
        }
        let asked = self
            .devices
            .iter()
            .any(|device| device.pair_state == PairState::RequestedByPeer);
        if asked {
            return "Pair request".to_string();
        }
        let mut connected = self.connected();
        match (connected.next(), connected.count()) {
            (Some(device), 0) => device.name.clone(),
            (Some(_), more) => format!("{} devices", more + 1),
            (None, _) if self.devices.iter().any(KdeConnectDevice::is_paired) => {
                "Not connected".to_string()
            }
            (None, _) => "No devices".to_string(),
        }
    }
}

/// Connected devices first, then paired ones, then by name, so rows do not
/// move when a battery report comes in.
pub fn sort_devices(devices: &mut [KdeConnectDevice]) {
    devices.sort_by_cached_key(|device| {
        (
            !device.is_connected(),
            !device.is_paired(),
            device.name.to_lowercase(),
            device.id.clone(),
        )
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KdeConnectCommand {
    Start,
    SetDetails(bool),
    Discover,
    RequestPairing(String),
    AcceptPairing(String),
    CancelPairing(String),
    Unpair(String),
    Ring(String),
    SendClipboard(String),
    Browse(String),
    SetPlugin {
        device: String,
        plugin: Plugin,
        enabled: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KdeConnectEvent {
    Snapshot(KdeConnectModel),
    Changed(KdeConnectModel),
    FilesReady(String),
    OperationFailed(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(name: &str, pair_state: PairState, reachable: bool) -> KdeConnectDevice {
        KdeConnectDevice {
            id: name.to_string(),
            name: name.to_string(),
            pair_state,
            reachable,
            ..KdeConnectDevice::default()
        }
    }

    #[test]
    fn the_summary_follows_the_daemon_then_the_devices() {
        let mut model = KdeConnectModel::default();
        assert_eq!(model.summary(), "Not installed");
        model.daemon = DaemonState::Stopped;
        assert_eq!(model.summary(), "Not running");
        model.daemon = DaemonState::Running;
        assert_eq!(model.summary(), "No devices");
        model.devices = vec![device("Phone", PairState::Paired, false)];
        assert_eq!(model.summary(), "Not connected");
        model.devices[0].reachable = true;
        assert_eq!(model.summary(), "Phone");
        model
            .devices
            .push(device("Tablet", PairState::Paired, true));
        assert_eq!(model.summary(), "2 devices");
        model
            .devices
            .push(device("Laptop", PairState::RequestedByPeer, true));
        assert_eq!(model.summary(), "Pair request");
    }

    #[test]
    fn the_status_shows_the_pairing_then_the_battery() {
        let mut phone = device("Phone", PairState::Paired, true);
        phone.battery = DeviceBattery::from_report(81, true);
        assert_eq!(phone.status(), "Connected · 81%");
        phone.mounting = true;
        assert_eq!(phone.status(), "Opening files");
        let stranger = device("Laptop", PairState::Requested, true);
        assert_eq!(stranger.status(), "Waiting for the device");
    }

    #[test]
    fn reports_without_a_value_are_dropped() {
        assert_eq!(DeviceBattery::from_report(-1, false), None);
        let battery = DeviceBattery::from_report(76, true).unwrap();
        assert_eq!(battery.icon_name(), "battery-level-80-charging-symbolic");
        assert_eq!(battery.label(), "76% · Charging");

        assert_eq!(Cellular::from_report("Unknown", -1), None);
        let cellular = Cellular::from_report("5G", 3).unwrap();
        assert_eq!(
            cellular.icon_name(),
            "network-cellular-signal-good-symbolic"
        );
        assert_eq!(Cellular::from_report("LTE", -1).unwrap().strength, None);
    }

    #[test]
    fn the_network_link_wins() {
        assert_eq!(
            LinkKind::from_providers(&["BluetoothLinkProvider", "LanLinkProvider"]),
            Some(LinkKind::Network)
        );
        assert_eq!(LinkKind::from_providers::<&str>(&[]), None);
    }

    #[test]
    fn connected_devices_sort_first() {
        let mut devices = vec![
            device("b", PairState::NotPaired, true),
            device("A", PairState::Paired, false),
            device("z", PairState::Paired, true),
        ];
        sort_devices(&mut devices);
        let names: Vec<&str> = devices.iter().map(|device| device.name.as_str()).collect();
        assert_eq!(names, ["z", "A", "b"]);
    }
}
