pub mod backend;
pub mod brightnessctl;
pub mod command;
pub mod ddc;
pub mod model;
mod process;
pub mod service;
pub mod snapshot;
pub mod sysfs;

pub use backend::{
    discover_first, resolve_device, BrightnessBackend, BrightnessBackendRef, BrightnessCandidate,
    BrightnessCapabilities, DiscoveredBrightness, ResolvedBrightness,
};
pub use brightnessctl::{BrightnessctlBackend, BrightnessctlConfig};
pub use command::{CommandBackend, CommandDeviceConfig};
pub use ddc::{
    parse_detect, parse_getvcp, DdcBackend, DdcBackendBridge, DdcDisplay, DdcValue, DdcutilBackend,
    DEFAULT_DDC_TIMEOUT, VCP_BRIGHTNESS,
};
pub use model::BrightnessCommand;
pub use model::BrightnessEvent;
pub use model::{
    clamp_percent, linear_percent_from_raw, linear_raw_from_percent, percent_from_raw,
    raw_from_percent, round_percent, BrightnessDevice, BrightnessDeviceId, BrightnessDeviceInfo,
    BrightnessKind, BrightnessReading, BrightnessSnapshotEntry, BrightnessSnapshotFile, DimReason,
    BRIGHTNESS_STEP, DIM_PERCENT, GAMMA, PERCENT_EPSILON,
};
pub use service::{BrightnessService, BrightnessServiceConfig};
pub use snapshot::{load as load_snapshot, remove as remove_snapshot, save as save_snapshot};
pub use sysfs::{backlight_score, SysfsLogindBackend, SysfsLogindConfig, SYSFS_ROOT};
