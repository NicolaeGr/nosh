//! The daemon-role try tree.
//!
//! Own the freedesktop notification name, proxy another daemon, or fall back to
//! a null role that logs and displays nothing. The service receives the same
//! request enum in the first two cases.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_channel::{Receiver, Sender};
use async_trait::async_trait;
use futures_util::StreamExt;
use tokio::sync::oneshot;
use zbus::fdo::{DBusProxy, RequestNameFlags, RequestNameReply};
use zbus::names::WellKnownName;
use zbus::object_server::SignalEmitter;
use zbus::{interface, Connection, OwnedVariant, Proxy};

use crate::error::BackendError;
use crate::notifications::model::{
    CAPABILITIES, SERVER_NAME, SERVER_VENDOR, SERVER_VERSION, SPEC_VERSION,
};

pub const NOTIFICATION_SERVICE: &str = "org.freedesktop.Notifications";
pub const NOTIFICATION_PATH: &str = "/org/freedesktop/Notifications";
pub const NOTIFICATION_INTERFACE: &str = "org.freedesktop.Notifications";

/// The longest a probe or a proxy call may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the null role lasts before the other roles are tried again.
const NULL_ROLE_RETRY: Duration = Duration::from_secs(30);

/// A `Notify` call waiting for an ID from the service.
pub struct NotifyRequest {
    pub app_name: String,
    pub replaces_id: u32,
    pub app_icon: String,
    pub summary: String,
    pub body: String,
    pub actions: Vec<String>,
    pub hints: HashMap<String, OwnedVariant>,
    pub expire_timeout: i32,
    pub reply: oneshot::Sender<u32>,
}

/// A request entering the service from the daemon role.
pub enum IncomingRequest {
    Notify(NotifyRequest),
    /// A client called `CloseNotification`. The reply says whether the
    /// notification was there.
    Close {
        id: u32,
        reply: oneshot::Sender<bool>,
    },
    /// A proxied daemon reported a close.
    ExternalClosed {
        id: u32,
        reason: u32,
    },
    /// A proxied daemon reported an action.
    ExternalAction {
        id: u32,
        action: String,
    },
}

/// Who answers `org.freedesktop.Notifications`.
pub enum DaemonRole {
    Owner,
    Proxy(Proxy<'static>),
    Null,
}

/// A running daemon role.
pub struct NotificationSession {
    pub name: &'static str,
    pub connection: Option<Connection>,
    pub incoming: Receiver<IncomingRequest>,
    pub role: DaemonRole,
    pub task: Option<tokio::task::JoinHandle<()>>,
}

#[async_trait]
pub trait NotificationBackend: Send + Sync {
    fn name(&self) -> &'static str;

    /// Checks whether the role can start. No bus name is claimed here.
    async fn probe(&self) -> Result<(), BackendError>;

    /// Claims the role. A failure lets the resolver try the next candidate.
    async fn start(&self) -> Result<NotificationSession, BackendError>;
}

pub type NotificationBackendRef = Arc<dyn NotificationBackend>;

type BackendFactory = Arc<dyn Fn() -> NotificationBackendRef + Send + Sync>;

/// A candidate in the daemon try tree.
#[derive(Clone)]
pub struct NotificationCandidate {
    pub name: &'static str,
    make: BackendFactory,
}

impl NotificationCandidate {
    pub fn new<F>(name: &'static str, make: F) -> Self
    where
        F: Fn() -> NotificationBackendRef + Send + Sync + 'static,
    {
        Self {
            name,
            make: Arc::new(make),
        }
    }

    pub fn create(&self) -> NotificationBackendRef {
        (self.make)()
    }
}

/// The default candidate list, most specific first.
pub fn default_candidates() -> Vec<NotificationCandidate> {
    vec![
        NotificationCandidate::new("own-daemon", || Arc::new(OwnDaemonBackend)),
        NotificationCandidate::new("existing-daemon-proxy", || {
            Arc::new(ExistingDaemonProxyBackend)
        }),
        NotificationCandidate::new("null-notification", || {
            Arc::new(NullNotificationBackend::default())
        }),
    ]
}

/// Owns the notification name and implements the freedesktop daemon.
pub struct OwnDaemonBackend;

#[async_trait]
impl NotificationBackend for OwnDaemonBackend {
    fn name(&self) -> &'static str {
        "own-daemon"
    }

    async fn probe(&self) -> Result<(), BackendError> {
        if name_has_owner(NOTIFICATION_SERVICE).await? {
            return Err(BackendError::Unavailable(
                "another process owns org.freedesktop.Notifications".to_string(),
            ));
        }
        Ok(())
    }

    async fn start(&self) -> Result<NotificationSession, BackendError> {
        let connection = session_connection().await?;
        // The object goes first: a client may call as soon as the name exists.
        let (requests_tx, incoming) = async_channel::unbounded();
        let interface = NotificationsInterface {
            requests: requests_tx,
        };
        if connection
            .object_server()
            .at(NOTIFICATION_PATH, interface)
            .await
            .map_err(unavailable)?
            .is_some()
        {
            return Err(BackendError::Unavailable(
                "the notification object path is already exported".to_string(),
            ));
        }

        let dbus = DBusProxy::new(&connection).await.map_err(unavailable)?;
        let name = WellKnownName::try_from(NOTIFICATION_SERVICE).map_err(invalid_name)?;
        let reply = dbus
            .request_name(name, RequestNameFlags::DO_NOT_QUEUE)
            .await
            .map_err(unavailable)?;

        if !matches!(
            reply,
            RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner
        ) {
            return Err(BackendError::Unavailable(format!(
                "cannot own {NOTIFICATION_SERVICE}: {reply}"
            )));
        }

        Ok(NotificationSession {
            name: self.name(),
            connection: Some(connection),
            incoming,
            role: DaemonRole::Owner,
            task: None,
        })
    }
}

/// Reads another process' notification daemon.
///
/// The freedesktop interface has no signal for new notifications, so this role
/// mirrors the close and action signals and forwards dismissal commands. The UI
/// receives the same request type when the other daemon exposes its own signals.
pub struct ExistingDaemonProxyBackend;

#[async_trait]
impl NotificationBackend for ExistingDaemonProxyBackend {
    fn name(&self) -> &'static str {
        "existing-daemon-proxy"
    }

    async fn probe(&self) -> Result<(), BackendError> {
        if !name_has_owner(NOTIFICATION_SERVICE).await? {
            return Err(BackendError::Unavailable(
                "no notification daemon is running".to_string(),
            ));
        }
        Ok(())
    }

    async fn start(&self) -> Result<NotificationSession, BackendError> {
        let connection = session_connection().await?;
        let proxy = Proxy::new_owned(
            connection.clone(),
            NOTIFICATION_SERVICE.to_string(),
            NOTIFICATION_PATH.to_string(),
            NOTIFICATION_INTERFACE.to_string(),
        )
        .await
        .map_err(unavailable)?;

        let info =
            tokio::time::timeout(CALL_TIMEOUT, proxy.call_method("GetServerInformation", &()))
                .await
                .map_err(|_| BackendError::Unavailable("the notification daemon timed out".into()))?
                .map_err(unavailable)?;
        if info
            .body()
            .deserialize::<(String, String, String, String)>()
            .is_err()
        {
            return Err(BackendError::Unavailable(
                "the notification daemon returned invalid server information".to_string(),
            ));
        }

        let mut closed = proxy
            .receive_signal("NotificationClosed")
            .await
            .map_err(unavailable)?;
        let mut invoked = proxy
            .receive_signal("ActionInvoked")
            .await
            .map_err(unavailable)?;
        let mut owner_changed = proxy.receive_owner_changed().await.map_err(unavailable)?;

        let (requests_tx, incoming) = async_channel::unbounded();
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    message = closed.next() => {
                        let Some(message) = message else { break };
                        let Ok((id, reason)) = message.body().deserialize::<(u32, u32)>() else {
                            continue;
                        };
                        if requests_tx
                            .send(IncomingRequest::ExternalClosed { id, reason })
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    message = invoked.next() => {
                        let Some(message) = message else { break };
                        let Ok((id, action)) = message.body().deserialize::<(u32, String)>() else {
                            continue;
                        };
                        if requests_tx
                            .send(IncomingRequest::ExternalAction { id, action })
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    owner = owner_changed.next() => {
                        match owner {
                            Some(Some(_)) => {}
                            Some(None) | None => break,
                        }
                    }
                }
            }
        });

        Ok(NotificationSession {
            name: self.name(),
            connection: Some(connection),
            incoming,
            role: DaemonRole::Proxy(proxy),
            task: Some(task),
        })
    }
}

/// Stands in while no daemon role is available. Requests cannot arrive because
/// no name is owned. The role ends by itself so the others are retried.
pub struct NullNotificationBackend {
    pub retry: Duration,
}

impl Default for NullNotificationBackend {
    fn default() -> Self {
        Self {
            retry: NULL_ROLE_RETRY,
        }
    }
}

#[async_trait]
impl NotificationBackend for NullNotificationBackend {
    fn name(&self) -> &'static str {
        "null-notification"
    }

    async fn probe(&self) -> Result<(), BackendError> {
        Ok(())
    }

    async fn start(&self) -> Result<NotificationSession, BackendError> {
        let (requests_tx, incoming) = async_channel::unbounded();
        let retry = self.retry;
        tracing::info!("no notification daemon role is available; notifications are logged only");
        Ok(NotificationSession {
            name: self.name(),
            connection: None,
            incoming,
            role: DaemonRole::Null,
            task: Some(tokio::spawn(async move {
                // Dropping the sender ends the session, and the service then
                // tries every role again.
                tokio::time::sleep(retry).await;
                drop(requests_tx);
            })),
        })
    }
}

struct NotificationsInterface {
    requests: Sender<IncomingRequest>,
}

#[interface(name = "org.freedesktop.Notifications")]
impl NotificationsInterface {
    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedVariant>,
        expire_timeout: i32,
    ) -> u32 {
        let (reply, response) = oneshot::channel();
        let request = NotifyRequest {
            app_name,
            replaces_id,
            app_icon,
            summary,
            body,
            actions,
            hints,
            expire_timeout,
            reply,
        };
        if self
            .requests
            .send(IncomingRequest::Notify(request))
            .await
            .is_err()
        {
            return 0;
        }
        response.await.unwrap_or(0)
    }

    async fn close_notification(&self, id: u32) -> zbus::fdo::Result<()> {
        let (reply, response) = oneshot::channel();
        let sent = self
            .requests
            .send(IncomingRequest::Close { id, reply })
            .await;
        if sent.is_ok() && response.await.unwrap_or(false) {
            return Ok(());
        }
        // The specification asks for an error without a message.
        Err(zbus::fdo::Error::Failed(String::new()))
    }

    async fn get_capabilities(&self) -> Vec<&'static str> {
        CAPABILITIES.to_vec()
    }

    async fn get_server_information(&self) -> (String, String, String, String) {
        (
            SERVER_NAME.to_string(),
            SERVER_VENDOR.to_string(),
            SERVER_VERSION.to_string(),
            SPEC_VERSION.to_string(),
        )
    }

    #[zbus(signal)]
    async fn notification_closed(
        emitter: &SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn action_invoked(emitter: &SignalEmitter<'_>, id: u32, action: &str)
        -> zbus::Result<()>;

    #[zbus(signal)]
    async fn activation_token(
        emitter: &SignalEmitter<'_>,
        id: u32,
        token: &str,
    ) -> zbus::Result<()>;
}

async fn session_connection() -> Result<Connection, BackendError> {
    Connection::session().await.map_err(unavailable)
}

async fn name_has_owner(name: &str) -> Result<bool, BackendError> {
    let connection = session_connection().await?;
    let dbus = DBusProxy::new(&connection).await.map_err(unavailable)?;
    let name = WellKnownName::try_from(name).map_err(invalid_name)?;
    dbus.name_has_owner(name.into()).await.map_err(unavailable)
}

fn unavailable(error: impl std::fmt::Display) -> BackendError {
    BackendError::Unavailable(error.to_string())
}

fn invalid_name(error: impl std::fmt::Display) -> BackendError {
    BackendError::Unavailable(format!("invalid bus name: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_try_tree_is_specific_first() {
        let candidates = default_candidates();
        let names: Vec<&str> = candidates.iter().map(|candidate| candidate.name).collect();

        assert_eq!(
            names,
            ["own-daemon", "existing-daemon-proxy", "null-notification"]
        );
    }

    #[tokio::test]
    async fn the_null_role_stays_open_and_then_ends() {
        let backend = NullNotificationBackend {
            retry: Duration::from_millis(50),
        };
        let session = backend.start().await.unwrap();

        assert_eq!(session.name, "null-notification");
        assert!(session.connection.is_none());
        assert!(matches!(session.role, DaemonRole::Null));
        assert!(!session.incoming.is_closed());
        assert!(session.incoming.recv().await.is_err());
    }
}
