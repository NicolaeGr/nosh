#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceActivity {
    Connecting,
    Disconnecting,
    Pairing,
    Cancelling,
}

impl DeviceActivity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Connecting => "Connecting",
            Self::Disconnecting => "Disconnecting",
            Self::Pairing => "Pairing",
            Self::Cancelling => "Cancelling",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BluetoothDevice {
    pub id: String,
    pub name: String,
    pub icon_name: String,
    pub paired: bool,
    pub connected: bool,
    pub battery: Option<u8>,
    pub activity: Option<DeviceActivity>,
}

impl BluetoothDevice {
    pub fn is_known(&self) -> bool {
        self.paired || self.connected
    }

    pub fn status(&self) -> String {
        if let Some(activity) = self.activity {
            return activity.label().to_string();
        }
        match (self.connected, self.battery) {
            (true, Some(battery)) => format!("Connected · {battery}%"),
            (true, None) => "Connected".to_string(),
            (false, _) if self.paired => "Not connected".to_string(),
            (false, _) => String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BluetoothModel {
    pub available: bool,
    pub powered: bool,
    pub scanning: bool,
    pub devices: Vec<BluetoothDevice>,
}

impl BluetoothModel {
    pub fn device(&self, id: &str) -> Option<&BluetoothDevice> {
        self.devices.iter().find(|device| device.id == id)
    }

    pub fn connected(&self) -> impl Iterator<Item = &BluetoothDevice> {
        self.devices.iter().filter(|device| device.connected)
    }

    pub fn summary(&self) -> String {
        if !self.available {
            return "Not available".to_string();
        }
        if !self.powered {
            return "Off".to_string();
        }
        let mut connected = self.connected();
        match (connected.next(), connected.count()) {
            (None, _) => "On".to_string(),
            (Some(device), 0) => device.name.clone(),
            (Some(_), more) => format!("{} devices", more + 1),
        }
    }

    pub fn icon_name(&self) -> &'static str {
        if !self.powered {
            "bluetooth-disabled-symbolic"
        } else if self.connected().next().is_some() {
            "bluetooth-active-symbolic"
        } else {
            "bluetooth-symbolic"
        }
    }
}

pub fn sort_devices(devices: &mut [BluetoothDevice]) {
    devices.sort_by_cached_key(|device| {
        (
            !device.connected,
            device.name.to_lowercase(),
            device.id.clone(),
        )
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingRequest {
    Confirm(String),
    Show(String),
    Enter,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingPrompt {
    pub device: String,
    pub request: PairingRequest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BluetoothCommand {
    SetPowered(bool),
    SetDetails(bool),
    Scan,
    Connect(String),
    Disconnect(String),
    Pair(String),
    AnswerPairing(String),
    CancelPairing(String),
    Forget(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BluetoothEvent {
    Snapshot(BluetoothModel),
    Changed(BluetoothModel),
    PairingRequested(PairingPrompt),
    OperationFailed(String),
    Unavailable,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(name: &str, connected: bool) -> BluetoothDevice {
        BluetoothDevice {
            id: name.to_string(),
            name: name.to_string(),
            paired: true,
            connected,
            ..BluetoothDevice::default()
        }
    }

    #[test]
    fn the_summary_names_the_connected_device() {
        let mut model = BluetoothModel::default();
        assert_eq!(model.summary(), "Not available");
        model.available = true;
        assert_eq!(model.summary(), "Off");
        model.powered = true;
        model.devices = vec![device("Mouse", false)];
        assert_eq!(model.summary(), "On");
        model.devices.push(device("Headphones", true));
        assert_eq!(model.summary(), "Headphones");
        model.devices.push(device("Keyboard", true));
        assert_eq!(model.summary(), "2 devices");
    }

    #[test]
    fn the_status_shows_the_activity_then_the_battery() {
        let mut headphones = device("Headphones", true);
        headphones.battery = Some(80);
        assert_eq!(headphones.status(), "Connected · 80%");
        headphones.activity = Some(DeviceActivity::Disconnecting);
        assert_eq!(headphones.status(), "Disconnecting");
    }

    #[test]
    fn connected_devices_sort_first() {
        let mut devices = vec![device("b", false), device("A", false), device("z", true)];
        sort_devices(&mut devices);
        let names: Vec<&str> = devices.iter().map(|device| device.name.as_str()).collect();
        assert_eq!(names, ["z", "A", "b"]);
    }
}
