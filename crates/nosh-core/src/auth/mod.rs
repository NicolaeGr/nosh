//! PAM password checks for the lock screen and the power menu.
//!
//! The polkit prompt only borrows [`Secret`]; polkit runs its own helper.

pub mod backend;
pub mod model;
pub mod pam;
pub mod service;

pub use backend::{AuthBackend, AuthBackendRef, PamBackend};
pub use model::AuthCommand;
pub use model::AuthEvent;
pub use model::{AuthFailure, AuthRequest, AuthResult, Secret};
pub use service::{AuthService, AuthServiceConfig};
