//! Power profiles from `power-profiles-daemon` or tuned-ppd.
//!
//! The daemon is a soft dependency. When it is missing the service reports
//! itself as unavailable and the quick settings control hides.

pub mod backend;
pub mod dbus;
pub mod model;
pub mod service;

pub use backend::{PowerProfilesBackend, PowerProfilesBackendEvent, PowerProfilesBackendRef};
pub use dbus::{
    DbusPowerProfilesBackend, LEGACY_POWER_PROFILES_INTERFACE, LEGACY_POWER_PROFILES_PATH,
    LEGACY_POWER_PROFILES_SERVICE, POWER_PROFILES_INTERFACE, POWER_PROFILES_PATH,
    POWER_PROFILES_SERVICE, PROPERTIES_INTERFACE,
};
pub use model::PowerProfileCommand;
pub use model::PowerProfilesEvent;
pub use model::{default_profiles, next_profile, PowerProfile, PowerProfilesModel};
pub use service::{PowerProfilesService, PowerProfilesServiceConfig};
