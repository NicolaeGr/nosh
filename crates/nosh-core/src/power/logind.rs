//! The logind D-Bus backend.
//!
//! Reads the `Can*` answers and calls the matching manager method. Logout
//! terminates the session object at `/session/auto`, which logind resolves to
//! the caller's session.

use tokio::sync::OnceCell;

use crate::error::BackendError;
use crate::power::backend::PowerBackend;
use crate::power::model::{PowerAction, PowerModel};

pub const LOGIND_SERVICE: &str = "org.freedesktop.login1";
pub const LOGIND_PATH: &str = "/org/freedesktop/login1";
pub const LOGIND_MANAGER: &str = "org.freedesktop.login1.Manager";
pub const LOGIND_SESSION_INTERFACE: &str = "org.freedesktop.login1.Session";
pub const LOGIND_SESSION_PATH: &str = "/org/freedesktop/login1/session/auto";
pub const LOGIND_USER_INTERFACE: &str = "org.freedesktop.login1.User";

/// The graphical session logind reports for the current user.
///
/// A shell started by the systemd user manager runs outside the logind session
/// cgroup, so `GetSessionByPID` fails for it. The `Display` property of the user
/// object names the session polkitd itself resolves through
/// `sd_pid_get_owner_uid` and `sd_uid_get_display`, which is the session an
/// authentication agent or a lock watcher must use.
pub async fn display_session(connection: &zbus::Connection) -> Result<String, BackendError> {
    let manager = zbus::Proxy::new(connection, LOGIND_SERVICE, LOGIND_PATH, LOGIND_MANAGER)
        .await
        .map_err(dbus_error)?;

    // The real user id, so the lookup matches the session owner.
    let uid = unsafe { libc::getuid() };
    let user_path: zbus::OwnedObjectPath =
        manager.call("GetUser", &(uid,)).await.map_err(dbus_error)?;
    let user = zbus::Proxy::new(
        connection,
        LOGIND_SERVICE,
        user_path.as_str(),
        LOGIND_USER_INTERFACE,
    )
    .await
    .map_err(dbus_error)?;

    let (session, _path): (String, zbus::OwnedObjectPath) =
        user.get_property("Display").await.map_err(dbus_error)?;
    if session.is_empty() {
        return Err(BackendError::Unavailable(
            "the user has no graphical session".to_string(),
        ));
    }
    Ok(session)
}

/// The answer to a logind `Can*` question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Capability {
    Yes,
    /// logind accepts the action only after another authentication step.
    Challenge,
    No,
}

pub struct LogindBackend {
    connection: OnceCell<zbus::Connection>,
}

impl LogindBackend {
    pub fn new() -> Self {
        Self {
            connection: OnceCell::new(),
        }
    }

    async fn connection(&self) -> Result<&zbus::Connection, BackendError> {
        self.connection
            .get_or_try_init(|| async {
                zbus::Connection::system()
                    .await
                    .map_err(|error| BackendError::Unavailable(error.to_string()))
            })
            .await
    }

    async fn manager(&self) -> Result<zbus::Proxy<'_>, BackendError> {
        let connection = self.connection().await?;
        zbus::Proxy::new(connection, LOGIND_SERVICE, LOGIND_PATH, LOGIND_MANAGER)
            .await
            .map_err(dbus_error)
    }

    async fn can(&self, method: &str) -> Result<bool, BackendError> {
        Ok(self.capability(method).await? != Capability::No)
    }

    async fn capability(&self, method: &str) -> Result<Capability, BackendError> {
        let proxy = self.manager().await?;
        let answer: String = proxy.call(method, &()).await.map_err(dbus_error)?;
        Ok(match answer.as_str() {
            "yes" => Capability::Yes,
            "challenge" => Capability::Challenge,
            _ => Capability::No,
        })
    }

    async fn call(&self, method: &str) -> Result<(), BackendError> {
        let proxy = self.manager().await?;
        proxy
            .call::<_, _, ()>(method, &(true,))
            .await
            .map_err(dbus_error)
    }

    async fn terminate_session(&self) -> Result<(), BackendError> {
        let connection = self.connection().await?;
        let proxy = zbus::Proxy::new(
            connection,
            LOGIND_SERVICE,
            LOGIND_SESSION_PATH,
            LOGIND_SESSION_INTERFACE,
        )
        .await
        .map_err(dbus_error)?;
        proxy
            .call::<_, _, ()>("Terminate", &())
            .await
            .map_err(dbus_error)
    }
}

impl Default for LogindBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl PowerBackend for LogindBackend {
    fn name(&self) -> &'static str {
        "logind"
    }

    async fn probe(&self) -> Result<(), BackendError> {
        // One denied capability does not mean the menu is unusable. Only a
        // logind that answers nothing disables the actions. Logout is still
        // tried, since it goes to the session object.
        let mut last = None;
        for method in ["CanPowerOff", "CanReboot", "CanSuspend", "CanHibernate"] {
            match self.can(method).await {
                Ok(_) => return Ok(()),
                Err(error) => last = Some(error),
            }
        }
        Err(last.unwrap_or_else(|| BackendError::Unavailable("logind did not answer".to_string())))
    }

    async fn read(&self) -> Result<PowerModel, BackendError> {
        let mut supported = Vec::new();
        let mut requires_auth = Vec::new();
        let mut answered = false;
        let mut last_error = None;

        for (action, method) in [
            (PowerAction::Shutdown, "CanPowerOff"),
            (PowerAction::Reboot, "CanReboot"),
            (PowerAction::Suspend, "CanSuspend"),
            (PowerAction::Hibernate, "CanHibernate"),
        ] {
            let capability = match self.capability(method).await {
                Ok(capability) => {
                    answered = true;
                    capability
                }
                Err(error) => {
                    // One unanswered capability drops one action, not the menu.
                    tracing::warn!(%error, method, "logind did not answer, dropping the action");
                    last_error = Some(error);
                    continue;
                }
            };
            match capability {
                Capability::No => {}
                Capability::Challenge => {
                    supported.push(action);
                    requires_auth.push(action);
                }
                Capability::Yes => supported.push(action),
            }
        }

        if !answered {
            if let Some(error) = last_error {
                return Err(error);
            }
        }

        // Logout only needs a session object, which the caller always has.
        supported.push(PowerAction::Logout);

        Ok(PowerModel {
            supported,
            requires_auth,
        })
    }

    async fn execute(&self, action: PowerAction) -> Result<(), BackendError> {
        match action {
            PowerAction::Shutdown => self.call("PowerOff").await,
            PowerAction::Reboot => self.call("Reboot").await,
            PowerAction::Suspend => self.call("Suspend").await,
            PowerAction::Hibernate => self.call("Hibernate").await,
            PowerAction::Logout => self.terminate_session().await,
        }
    }
}

fn dbus_error(error: zbus::Error) -> BackendError {
    if let zbus::Error::MethodError(name, _, _) = &error {
        if let Some(message) = method_error_message(name.as_str()) {
            // The user-facing text drops the D-Bus details, so they go to the log.
            tracing::debug!(%error, "logind answered with an error");
            return BackendError::Message(message.to_string());
        }
    }
    BackendError::Unavailable(error.to_string())
}

/// The user-facing text for an error name logind or the bus returns.
///
/// `None` means logind itself could not be reached, which the caller reports
/// as an unavailable backend. Any other method error gets its own line, or a
/// generic one, instead of claiming that logind is missing.
fn method_error_message(name: &str) -> Option<&'static str> {
    let message = match name {
        "org.freedesktop.DBus.Error.ServiceUnknown"
        | "org.freedesktop.DBus.Error.NameHasNoOwner"
        | "org.freedesktop.DBus.Error.Disconnected" => return None,
        "org.freedesktop.login1.NotInControl"
        | "org.freedesktop.login1.AccessDenied"
        | "org.freedesktop.DBus.Error.AccessDenied" => "The system did not allow this action",
        "org.freedesktop.login1.InteractiveAuthenticationRequired"
        | "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired" => {
            "The system requires another form of authentication"
        }
        "org.freedesktop.login1.BlockedByInhibitorLock" => "An application is blocking this action",
        "org.freedesktop.login1.OperationInProgress" => {
            "Another shutdown or sleep is already in progress"
        }
        "org.freedesktop.login1.SleepVerbNotSupported" => "This system cannot do this action",
        "org.freedesktop.login1.NoSuchSession" | "org.freedesktop.login1.NoSessionForPID" => {
            "The session could not be found"
        }
        "org.freedesktop.DBus.Error.NoReply" | "org.freedesktop.DBus.Error.Timeout" => {
            "The system did not answer in time"
        }
        _ => "The system could not run this action",
    };
    Some(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_logind_errors_get_their_own_message() {
        assert_eq!(
            method_error_message("org.freedesktop.login1.BlockedByInhibitorLock"),
            Some("An application is blocking this action")
        );
        assert_eq!(
            method_error_message("org.freedesktop.DBus.Error.NoReply"),
            Some("The system did not answer in time")
        );
    }

    #[test]
    fn only_a_missing_logind_is_unavailable() {
        assert_eq!(
            method_error_message("org.example.Whatever"),
            Some("The system could not run this action")
        );
        assert_eq!(
            method_error_message("org.freedesktop.DBus.Error.ServiceUnknown"),
            None
        );
    }
}
