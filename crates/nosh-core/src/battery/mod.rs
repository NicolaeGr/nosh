pub mod backend;
pub mod model;
pub mod service;
pub mod upower;

pub use backend::{
    resolve_battery, BatteryBackend, BatteryBackendEvent, BatteryBackendRef, BatteryCandidate,
    ResolvedBattery,
};
pub use model::BatteryEvent;
pub use model::{
    icon_name, normalize_percentage, tooltip, BatteryModel, BatteryProperties, BatteryState,
    ICON_FULL_CHARGED, ICON_MISSING, TYPE_BATTERY, TYPE_LINE_POWER,
};
pub use service::{BatteryService, BatteryServiceConfig};
pub use upower::{
    UpowerBackend, DEVICE_INTERFACE, DISPLAY_DEVICE_PATH, PROPERTIES_INTERFACE, UPOWER_INTERFACE,
    UPOWER_PATH, UPOWER_SERVICE,
};
