//! The freedesktop notification daemon, store, and persistence.

pub mod backend;
pub mod image;
pub mod model;
pub mod persistence;
pub mod service;
pub mod store;

pub use backend::{
    default_candidates, DaemonRole, ExistingDaemonProxyBackend, IncomingRequest,
    NotificationBackend, NotificationBackendRef, NotificationCandidate, NotificationSession,
    NotifyRequest, NullNotificationBackend, OwnDaemonBackend, NOTIFICATION_INTERFACE,
    NOTIFICATION_PATH, NOTIFICATION_SERVICE,
};
pub use model::NotificationCommand;
pub use model::NotificationEvent;
pub use model::{
    ClosedReason, Notification, NotificationAction, NotificationModel, NotificationSettings,
    Urgency,
};
pub use service::{NotificationService, NotificationServiceConfig};
pub use store::NotificationStore;
