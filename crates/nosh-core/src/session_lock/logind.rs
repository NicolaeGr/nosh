//! The logind session lock watcher.
//!
//! `loginctl lock-session` emits `Lock` on the caller's session object. The
//! object path is resolved through `GetSessionByPID`, because `session/auto`
//! is a method alias and does not carry the signals of the real session. A
//! shell started by the systemd user manager is outside the session cgroup, so
//! `XDG_SESSION_ID` and the user's display session are the fallbacks.
//!
//! `PrepareForSleep` comes from the manager, and the sleep inhibitor is a file
//! descriptor logind hands out: closing it releases the inhibitor.

use std::sync::Mutex;

use async_channel::Sender;
use futures_util::StreamExt;
use tokio::sync::OnceCell;
use zbus::OwnedObjectPath;

use crate::error::BackendError;
use crate::power::logind::{
    display_session, LOGIND_MANAGER, LOGIND_PATH, LOGIND_SERVICE, LOGIND_SESSION_INTERFACE,
};
use crate::session_lock::backend::{SessionLockBackend, SessionLockSignal, SleepInhibitor};

pub struct LogindSessionLockBackend {
    connection: OnceCell<zbus::Connection>,
    /// The session the watch resolved, reused for `SetLockedHint`.
    session: Mutex<Option<OwnedObjectPath>>,
}

impl LogindSessionLockBackend {
    pub fn new() -> Self {
        Self {
            connection: OnceCell::new(),
            session: Mutex::new(None),
        }
    }

    async fn manager(&self) -> Result<zbus::Proxy<'static>, BackendError> {
        let connection = self.connection().await?;
        zbus::Proxy::new(connection, LOGIND_SERVICE, LOGIND_PATH, LOGIND_MANAGER)
            .await
            .map_err(dbus_error)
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

    async fn session_path(&self) -> Result<OwnedObjectPath, BackendError> {
        let connection = self.connection().await?;
        let manager = self.manager().await?;

        // logind resolves the pid through the session cgroup. A shell started
        // outside the session (a transient unit, for example) still has
        // XDG_SESSION_ID, and GetSession applies the object path escaping.
        match manager
            .call("GetSessionByPID", &(std::process::id(),))
            .await
        {
            Ok(path) => Ok(path),
            Err(error) => {
                if let Ok(id) = std::env::var("XDG_SESSION_ID") {
                    if !id.is_empty() {
                        return manager.call("GetSession", &(id,)).await.map_err(dbus_error);
                    }
                }

                // Under a session manager such as UWSM the shell has no
                // session of its own. The display session is the one that
                // carries the lock signal.
                let id = display_session(connection).await.map_err(|_| {
                    BackendError::Unavailable(format!("the session is unknown: {error}"))
                })?;
                manager.call("GetSession", &(id,)).await.map_err(dbus_error)
            }
        }
    }

    async fn watch_session(&self, signals: &Sender<SessionLockSignal>) -> Result<(), BackendError> {
        let connection = self.connection().await?;
        let path = self.session_path().await?;
        let session = zbus::Proxy::new(
            connection,
            LOGIND_SERVICE,
            path.as_str(),
            LOGIND_SESSION_INTERFACE,
        )
        .await
        .map_err(dbus_error)?;
        *self
            .session
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(path.clone());
        let manager = self.manager().await?;

        let mut lock = session.receive_signal("Lock").await.map_err(dbus_error)?;
        let mut unlock = session.receive_signal("Unlock").await.map_err(dbus_error)?;
        let mut sleep = manager
            .receive_signal("PrepareForSleep")
            .await
            .map_err(dbus_error)?;

        loop {
            let signal = tokio::select! {
                signal = lock.next() => signal.map(|_| SessionLockSignal::Lock),
                signal = unlock.next() => signal.map(|_| SessionLockSignal::Unlock),
                signal = sleep.next() => match signal {
                    Some(message) => match message.body().deserialize::<bool>() {
                        Ok(start) => Some(SessionLockSignal::PrepareForSleep(start)),
                        Err(error) => {
                            tracing::debug!(%error, "ignoring a malformed PrepareForSleep");
                            continue;
                        }
                    },
                    None => None,
                },
            };
            let Some(signal) = signal else {
                return Err(BackendError::Unavailable(
                    "the logind signal stream ended".to_string(),
                ));
            };
            if signals.send(signal).await.is_err() {
                return Ok(());
            }
        }
    }
}

impl Default for LogindSessionLockBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl SessionLockBackend for LogindSessionLockBackend {
    fn name(&self) -> &'static str {
        "logind"
    }

    async fn probe(&self) -> Result<(), BackendError> {
        self.session_path().await.map(|_| ())
    }

    async fn watch(&self, signals: Sender<SessionLockSignal>) -> Result<(), BackendError> {
        self.watch_session(&signals).await
    }

    async fn inhibit_sleep(&self) -> Result<SleepInhibitor, BackendError> {
        let manager = self.manager().await?;
        let fd: zbus::OwnedFd = manager
            .call(
                "Inhibit",
                &("sleep", "nosh", "Lock the screen before sleep", "delay"),
            )
            .await
            .map_err(dbus_error)?;
        Ok(Box::new(fd))
    }

    async fn set_locked_hint(&self, locked: bool) -> Result<(), BackendError> {
        let path = self
            .session
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        let path = match path {
            Some(path) => path,
            None => self.session_path().await?,
        };
        let connection = self.connection().await?;
        let session = zbus::Proxy::new(
            connection,
            LOGIND_SERVICE,
            path.as_str(),
            LOGIND_SESSION_INTERFACE,
        )
        .await
        .map_err(dbus_error)?;
        session
            .call::<_, _, ()>("SetLockedHint", &(locked,))
            .await
            .map_err(dbus_error)
    }
}

fn dbus_error(error: zbus::Error) -> BackendError {
    BackendError::Unavailable(error.to_string())
}
