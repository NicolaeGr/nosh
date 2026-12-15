//! The notification service.
//!
//! Owns the daemon role, the store, the history, DND, every timeout, and
//! persistence. The UI receives typed events and never sees D-Bus.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_channel::Receiver;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use zbus::Connection;

use crate::backoff::{Backoff, RetryPolicy};
use crate::error::NotificationError;
use crate::event::Emitter;
use crate::notifications::backend::{
    default_candidates, DaemonRole, IncomingRequest, NotificationBackendRef, NotificationCandidate,
    NotificationSession, NotifyRequest, NOTIFICATION_INTERFACE, NOTIFICATION_PATH,
};
use crate::notifications::image::{normalize_image_hints, prune_cache};
use crate::notifications::model::{
    parse_actions, sanitize_body, sanitize_label, ClosedReason, Notification, NotificationModel,
    NotificationSettings, ACTION_DISMISS, ACTION_EXPIRE, HINT_ICON_DATA, STORED_HINTS,
};
use crate::notifications::persistence;
use crate::notifications::store::NotificationStore;
use crate::notifications::NotificationCommand;
use crate::notifications::NotificationEvent;
use crate::paths::NoshPaths;
use crate::service::{seed, wait_or_closed};

/// The debounce for state writes.
pub const FLUSH_DELAY: Duration = Duration::from_millis(500);
/// A popup the pointer has left stays at least this long.
const MIN_RESUME: Duration = Duration::from_secs(1);
const SIGNAL_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
pub struct NotificationServiceConfig {
    pub retry: RetryPolicy,
    /// A session that lasted this long resets the backoff.
    pub stable_connection: Duration,
    /// How long to wait after a change before writing the state file.
    pub flush_delay: Duration,
    pub settings: NotificationSettings,
    /// Resolved config and state paths. `None` disables persistence and the
    /// image cache.
    pub paths: Option<NoshPaths>,
}

impl Default for NotificationServiceConfig {
    fn default() -> Self {
        Self {
            retry: RetryPolicy::default(),
            stable_connection: Duration::from_secs(5),
            flush_delay: FLUSH_DELAY,
            settings: NotificationSettings::default(),
            paths: None,
        }
    }
}

pub struct NotificationService {
    candidates: Vec<NotificationCandidate>,
    config: NotificationServiceConfig,
}

impl NotificationService {
    pub fn from_env() -> Self {
        Self::from_env_with(NotificationServiceConfig::default())
    }

    pub fn from_env_with(mut config: NotificationServiceConfig) -> Self {
        if config.paths.is_none() {
            config.paths = NoshPaths::from_env().ok();
        }
        Self::with_candidates(default_candidates(), config)
    }

    pub fn with_candidates(
        candidates: Vec<NotificationCandidate>,
        config: NotificationServiceConfig,
    ) -> Self {
        Self { candidates, config }
    }

    /// Runs until the command receiver closes or the event receiver is dropped.
    pub async fn run(
        self,
        commands: Receiver<NotificationCommand>,
        events: impl Into<Emitter<NotificationEvent>>,
    ) {
        let events = events.into();
        let mut store = self.load_store();
        let mut settings = self.config.settings.clone();
        let mut backoff = Backoff::new(self.config.retry, seed());

        loop {
            if commands.is_closed() || events.is_closed() {
                return;
            }

            let Some(session) = self.start_session().await else {
                tracing::debug!("no notification daemon role is available");
                if report_unavailable(&events).await.is_err() {
                    return;
                }
                let delay = backoff.next_delay();
                if wait_or_closed(&commands, delay).await {
                    return;
                }
                continue;
            };

            if announce(&events, &store, &settings).await.is_err() {
                return;
            }

            let connected_at = Instant::now();
            let outcome = run_session(
                session,
                store,
                settings,
                &commands,
                &events,
                self.config.paths.as_ref(),
                self.config.flush_delay,
            )
            .await;
            store = outcome.store;
            settings = outcome.settings;
            // The IDs belonged to the role that ended, so nobody can close
            // these any more.
            store.archive_live();

            if outcome.shutdown {
                return;
            }

            if report_unavailable(&events).await.is_err() {
                return;
            }

            if connected_at.elapsed() >= self.config.stable_connection {
                backoff.reset();
            }
            let delay = backoff.next_delay();
            tracing::debug!(?delay, "reconnecting the notification daemon");
            if wait_or_closed(&commands, delay).await {
                return;
            }
        }
    }

    async fn start_session(&self) -> Option<NotificationSession> {
        for candidate in &self.candidates {
            let backend: NotificationBackendRef = candidate.create();
            if let Err(error) = backend.probe().await {
                tracing::debug!(
                    backend = candidate.name,
                    %error,
                    "notification backend probe failed"
                );
                continue;
            }

            match backend.start().await {
                Ok(session) => {
                    tracing::info!(backend = session.name, "selected notification backend");
                    return Some(session);
                }
                Err(error) => {
                    tracing::debug!(
                        backend = candidate.name,
                        %error,
                        "notification backend failed to start"
                    );
                }
            }
        }

        None
    }

    fn load_store(&self) -> NotificationStore {
        let mut store = NotificationStore::new();
        let Some(paths) = &self.config.paths else {
            return store;
        };
        match persistence::load(&paths.notifications_store()) {
            Ok(state) => persistence::restore(&mut store, state),
            Err(error) => {
                tracing::warn!(%error, "the notification state could not be loaded");
                if matches!(error, NotificationError::Parse { .. }) {
                    match persistence::set_aside(&paths.notifications_store()) {
                        Ok(path) => {
                            tracing::warn!(path = %path.display(), "kept the unreadable state file")
                        }
                        Err(error) => {
                            tracing::warn!(%error, "the unreadable state file could not be kept")
                        }
                    }
                }
            }
        }
        store
    }
}

struct SessionOutcome {
    store: NotificationStore,
    settings: NotificationSettings,
    shutdown: bool,
}

/// How far the timeout of a live notification has come. One without an entry
/// has not started, or never expires.
#[derive(Debug, Clone, Copy)]
enum Timeout {
    Running { deadline: Instant },
    Paused { remaining: Duration },
}

struct SessionRunner {
    connection: Option<Connection>,
    role: DaemonRole,
    events: Emitter<NotificationEvent>,
    settings: NotificationSettings,
    store: NotificationStore,
    cache_dir: Option<PathBuf>,
    store_path: Option<PathBuf>,
    timeouts: HashMap<u32, Timeout>,
    dirty: bool,
    closed: bool,
}

impl SessionRunner {
    async fn handle_request(&mut self, request: IncomingRequest) {
        match request {
            IncomingRequest::Notify(request) => self.notify(request).await,
            IncomingRequest::Close { id, reply } => {
                // An application may also take back one that already expired.
                let found = self.close(id, ClosedReason::Closed).await || self.forget(id).await;
                let _ = reply.send(found);
            }
            IncomingRequest::ExternalClosed { id, reason } => {
                self.close(id, ClosedReason::from_u32(reason)).await;
            }
            IncomingRequest::ExternalAction { id, action } => {
                self.emit(NotificationEvent::Invoked { id, action }).await;
            }
        }
    }

    async fn handle_command(&mut self, command: NotificationCommand) {
        match command {
            NotificationCommand::Dismiss(id) => {
                self.forward_dismiss(id).await;
                self.close(id, ClosedReason::DismissedByUser).await;
            }
            NotificationCommand::StartTimeout(id) => self.start_timeout(id),
            NotificationCommand::StartAllTimeouts => {
                let open: Vec<u32> = self.store.live().map(|entry| entry.id).collect();
                for id in open {
                    self.start_timeout(id);
                }
            }
            NotificationCommand::PauseTimeout(id) => self.pause_timeout(id),
            NotificationCommand::Invoke {
                id,
                action,
                activation_token,
            } => self.invoke(id, action, activation_token).await,
            NotificationCommand::Forget(id) => {
                self.forget(id).await;
            }
            NotificationCommand::ClearAll => {
                let open: Vec<u32> = self.store.live().map(|entry| entry.id).collect();
                for id in open {
                    self.close(id, ClosedReason::DismissedByUser).await;
                }
                self.store.clear_history();
                self.dirty = true;
                self.emit(NotificationEvent::HistoryCleared).await;
            }
            NotificationCommand::SetDnd(enabled) => {
                if self.settings.dont_disturb != enabled {
                    self.settings.dont_disturb = enabled;
                    self.emit(NotificationEvent::DndChanged { enabled }).await;
                }
            }
        }
    }

    async fn notify(&mut self, request: NotifyRequest) {
        let mut hints = request.hints;
        if !request.app_icon.is_empty() {
            // The icon name outranks the deprecated raw icon.
            hints.remove(HINT_ICON_DATA);
        }
        if let Some(cache_dir) = self.cache_dir.clone() {
            hints = tokio::task::spawn_blocking(move || {
                normalize_image_hints(&mut hints, &cache_dir);
                hints
            })
            .await
            .unwrap_or_default();
        }
        hints.retain(|key, _| STORED_HINTS.contains(&key.as_str()));

        // The specification returns `replaces_id` unchanged, also when that
        // notification has already expired or was closed.
        let id = if request.replaces_id != 0 {
            request.replaces_id
        } else {
            self.store.allocate_id()
        };
        self.forget(id).await;
        let notification = Notification {
            id,
            app_name: sanitize_label(&request.app_name),
            app_icon: sanitize_label(&request.app_icon),
            summary: sanitize_label(&request.summary),
            body: sanitize_body(&request.body),
            actions: parse_actions(&request.actions),
            hints,
            expire_timeout: request.expire_timeout,
            time: now(),
        };

        self.timeouts.remove(&id);
        let replaced = self.store.insert(notification.clone());
        self.dirty = true;
        // The text stays out of the log, because it can be private.
        tracing::info!(id, app = %notification.app_name, replaced, "notification received");
        let _ = request.reply.send(id);

        self.emit(NotificationEvent::Received {
            notification,
            replaced,
            suppress_popup: self.settings.dont_disturb,
        })
        .await;

        while let Some(oldest) = self.store.overflow() {
            self.close(oldest, ClosedReason::Expired).await;
        }
    }

    /// Ends a live notification and returns whether there was one. An expired
    /// one goes into the history unless it is transient.
    async fn close(&mut self, id: u32, reason: ClosedReason) -> bool {
        let Some(notification) = self.store.remove(id) else {
            return false;
        };
        self.timeouts.remove(&id);
        self.dirty = true;

        if matches!(self.role, DaemonRole::Owner) {
            self.signal("NotificationClosed", &(id, reason.as_u32()))
                .await;
        }
        if reason == ClosedReason::Expired && !notification.is_transient() {
            self.store.archive(notification.clone());
            self.emit(NotificationEvent::Archived(notification)).await;
        }
        self.emit(NotificationEvent::Closed { id, reason }).await;
        true
    }

    /// Removes a history entry and returns whether there was one.
    async fn forget(&mut self, id: u32) -> bool {
        let found = self.store.forget(id);
        if found {
            self.dirty = true;
            self.emit(NotificationEvent::Forgotten(id)).await;
        }
        found
    }

    async fn invoke(&mut self, id: u32, action: String, activation_token: Option<String>) {
        let Some(notification) = self.store.get(id) else {
            return;
        };
        let resident = notification.is_resident();

        if matches!(self.role, DaemonRole::Owner) {
            // The token has to arrive before the action that uses it.
            if let Some(token) = activation_token {
                self.signal("ActivationToken", &(id, token)).await;
            }
            self.signal("ActionInvoked", &(id, action.as_str())).await;
        }
        self.emit(NotificationEvent::Invoked {
            id,
            action: action.clone(),
        })
        .await;

        let reason = match action.as_str() {
            ACTION_DISMISS => Some(ClosedReason::DismissedByUser),
            ACTION_EXPIRE => Some(ClosedReason::Expired),
            _ if resident => None,
            _ => Some(ClosedReason::Closed),
        };
        if let Some(reason) = reason {
            self.close(id, reason).await;
        }
    }

    fn start_timeout(&mut self, id: u32) {
        let Some(notification) = self.store.get(id) else {
            return;
        };
        let duration = match self.timeouts.get(&id) {
            Some(Timeout::Running { .. }) => return,
            Some(Timeout::Paused { remaining }) => Some((*remaining).max(MIN_RESUME)),
            None => self.settings.timeout_for(notification),
        };
        if let Some(duration) = duration {
            let deadline = Instant::now() + duration;
            self.timeouts.insert(id, Timeout::Running { deadline });
        }
    }

    fn pause_timeout(&mut self, id: u32) {
        if let Some(timeout) = self.timeouts.get_mut(&id) {
            if let Timeout::Running { deadline } = *timeout {
                let remaining = deadline.saturating_duration_since(Instant::now());
                *timeout = Timeout::Paused { remaining };
            }
        }
    }

    /// The running timeout that ends first.
    fn next_deadline(&self) -> Option<(Instant, u32)> {
        self.timeouts
            .iter()
            .filter_map(|(id, timeout)| match timeout {
                Timeout::Running { deadline } => Some((*deadline, *id)),
                Timeout::Paused { .. } => None,
            })
            .min()
    }

    async fn emit(&mut self, event: NotificationEvent) {
        if self.events.send(event).await.is_err() {
            self.closed = true;
        }
    }

    async fn signal<B>(&self, name: &'static str, body: &B)
    where
        B: serde::Serialize + zbus::DynamicType,
    {
        let Some(connection) = &self.connection else {
            return;
        };
        let result = tokio::time::timeout(
            SIGNAL_TIMEOUT,
            connection.emit_signal(
                None::<&str>,
                NOTIFICATION_PATH,
                NOTIFICATION_INTERFACE,
                name,
                body,
            ),
        )
        .await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::debug!(%error, name, "a notification signal was not delivered")
            }
            Err(_) => tracing::debug!(name, "a notification signal timed out"),
        }
    }

    async fn forward_dismiss(&self, id: u32) {
        let DaemonRole::Proxy(proxy) = &self.role else {
            return;
        };
        let _ = tokio::time::timeout(
            SIGNAL_TIMEOUT,
            proxy.call_method("CloseNotification", &(id,)),
        )
        .await;
    }

    /// Starts writing the current state on a blocking thread, so a slow disk
    /// does not delay a `Notify` reply.
    fn save(&mut self) -> Option<JoinHandle<()>> {
        self.dirty = false;
        let path = self.store_path.clone()?;
        let cache_dir = self.cache_dir.clone();
        let store = self.store.clone();
        Some(tokio::task::spawn_blocking(move || {
            if let Err(error) = persistence::save(&path, &store) {
                tracing::warn!(%error, "the notification state could not be saved");
            }
            if let Some(cache_dir) = cache_dir {
                let used: HashSet<PathBuf> = store
                    .live()
                    .chain(store.history())
                    .filter_map(Notification::image_path)
                    .map(PathBuf::from)
                    .collect();
                prune_cache(&cache_dir, &used);
            }
        }))
    }
}

/// Sleeps until the instant, or forever without one.
async fn sleep_until(instant: Option<Instant>) {
    match instant {
        Some(instant) => tokio::time::sleep_until(instant).await,
        None => std::future::pending().await,
    }
}

async fn finish_save(saving: &mut Option<JoinHandle<()>>) {
    match saving {
        Some(task) => {
            if let Err(error) = task.await {
                tracing::warn!(%error, "the notification state write panicked");
            }
            *saving = None;
        }
        None => std::future::pending().await,
    }
}

async fn run_session(
    session: NotificationSession,
    store: NotificationStore,
    settings: NotificationSettings,
    commands: &Receiver<NotificationCommand>,
    events: &Emitter<NotificationEvent>,
    paths: Option<&NoshPaths>,
    flush_delay: Duration,
) -> SessionOutcome {
    let NotificationSession {
        name: _,
        connection,
        incoming,
        role,
        task,
    } = session;
    let mut runner = SessionRunner {
        connection,
        role,
        events: events.clone(),
        settings,
        store,
        cache_dir: paths.map(NoshPaths::notifications_cache),
        store_path: paths.map(NoshPaths::notifications_store),
        timeouts: HashMap::new(),
        dirty: false,
        closed: false,
    };

    let mut flush_at: Option<Instant> = None;
    let mut saving: Option<JoinHandle<()>> = None;

    let shutdown = loop {
        let expiry = runner.next_deadline();
        tokio::select! {
            result = commands.recv() => {
                let Ok(command) = result else { break true };
                runner.handle_command(command).await;
            }
            request = incoming.recv() => {
                let Ok(request) = request else { break false };
                runner.handle_request(request).await;
            }
            _ = sleep_until(expiry.map(|(deadline, _)| deadline)) => {
                if let Some((_, id)) = expiry {
                    runner.close(id, ClosedReason::Expired).await;
                }
            }
            _ = sleep_until(flush_at), if saving.is_none() => {
                flush_at = None;
                saving = runner.save();
            }
            _ = finish_save(&mut saving) => {}
        }

        if runner.closed {
            break true;
        }
        if runner.dirty && flush_at.is_none() {
            flush_at = Some(Instant::now() + flush_delay);
        }
    };

    if let Some(task) = task {
        task.abort();
    }
    if saving.is_some() {
        finish_save(&mut saving).await;
    }
    if runner.dirty {
        saving = runner.save();
        if saving.is_some() {
            finish_save(&mut saving).await;
        }
    }

    SessionOutcome {
        store: runner.store,
        settings: runner.settings,
        shutdown,
    }
}

async fn announce(
    events: &Emitter<NotificationEvent>,
    store: &NotificationStore,
    settings: &NotificationSettings,
) -> Result<(), ()> {
    let model = NotificationModel {
        notifications: store.live().cloned().collect(),
        history: store.history().to_vec(),
        settings: settings.clone(),
    };
    events
        .send(NotificationEvent::Snapshot(model))
        .await
        .map_err(|_| ())
}

async fn report_unavailable(events: &Emitter<NotificationEvent>) -> Result<(), ()> {
    events
        .send(NotificationEvent::Unavailable)
        .await
        .map_err(|_| ())
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Event;
    use async_channel::Sender;
    use async_trait::async_trait;
    use std::sync::Arc;
    use tokio::sync::oneshot;
    use tokio::sync::Mutex;

    use crate::error::BackendError;
    use crate::notifications::backend::{NotificationBackend, NotificationBackendRef};
    use crate::notifications::model::Urgency;

    struct Harness {
        requests: Sender<IncomingRequest>,
        commands: Sender<NotificationCommand>,
        events: Receiver<Event>,
        _temp: tempfile::TempDir,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Harness {
        fn start(settings: NotificationSettings) -> Self {
            let (requests, incoming) = async_channel::unbounded();
            let slot = Arc::new(Mutex::new(Some(incoming)));
            let make_slot = Arc::clone(&slot);
            let candidates = vec![NotificationCandidate::new("fake", move || {
                let incoming = Arc::clone(&make_slot);
                Arc::new(FactoryBackend { incoming }) as NotificationBackendRef
            })];
            let temp = tempfile::tempdir().unwrap();
            let paths = NoshPaths {
                config_dir: temp.path().join("config"),
                data_dir: temp.path().join("data"),
                cache_dir: temp.path().join("cache"),
                state_dir: temp.path().join("state"),
                runtime_dir: None,
            };
            let config = NotificationServiceConfig {
                settings,
                paths: Some(paths),
                flush_delay: Duration::from_millis(10),
                ..NotificationServiceConfig::default()
            };
            let service = NotificationService::with_candidates(candidates, config);
            let (commands, command_rx) = async_channel::unbounded();
            let (event_tx, events) = async_channel::unbounded();
            let handle = tokio::spawn(service.run(command_rx, event_tx));
            Self {
                requests,
                commands,
                events,
                _temp: temp,
                handle,
            }
        }

        async fn notify(&self, summary: &str, replaces_id: u32, timeout: i32) -> u32 {
            let (reply, response) = oneshot::channel();
            self.requests
                .send(IncomingRequest::Notify(NotifyRequest {
                    app_name: "test".to_string(),
                    replaces_id,
                    app_icon: "icon".to_string(),
                    summary: summary.to_string(),
                    body: "<b>body</b>".to_string(),
                    actions: vec!["default".to_string(), "Open".to_string()],
                    hints: HashMap::new(),
                    expire_timeout: timeout,
                    reply,
                }))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(1), response)
                .await
                .unwrap()
                .unwrap()
        }

        async fn next_notification(&self) -> NotificationEvent {
            loop {
                let event = tokio::time::timeout(Duration::from_secs(2), self.events.recv())
                    .await
                    .expect("timed out waiting for an event")
                    .expect("the event channel closed");
                if let Event::Notifications(event) = event {
                    return event;
                }
            }
        }

        async fn close(self) {
            self.commands.close();
            let _ = tokio::time::timeout(Duration::from_secs(1), self.handle).await;
        }
    }

    struct FactoryBackend {
        incoming: Arc<Mutex<Option<Receiver<IncomingRequest>>>>,
    }

    #[async_trait]
    impl NotificationBackend for FactoryBackend {
        fn name(&self) -> &'static str {
            "fake"
        }

        async fn probe(&self) -> Result<(), BackendError> {
            Ok(())
        }

        async fn start(&self) -> Result<NotificationSession, BackendError> {
            let incoming = self.incoming.lock().await.take().ok_or_else(|| {
                BackendError::Unavailable("the fake backend was already started".to_string())
            })?;
            Ok(NotificationSession {
                name: self.name(),
                connection: None,
                incoming,
                role: DaemonRole::Null,
                task: None,
            })
        }
    }

    fn received(event: NotificationEvent) -> (Notification, bool, bool) {
        match event {
            NotificationEvent::Received {
                notification,
                replaced,
                suppress_popup,
            } => (notification, replaced, suppress_popup),
            other => panic!("expected a received event, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn notify_stores_the_payload_and_returns_an_id() {
        let harness = Harness::start(NotificationSettings::default());
        let snapshot = harness.next_notification().await;
        assert!(matches!(snapshot, NotificationEvent::Snapshot(_)));

        let id = harness.notify("hello", 0, 0).await;
        let (notification, replaced, suppress) = received(harness.next_notification().await);

        assert_eq!(id, 1);
        assert_eq!(notification.id, 1);
        assert_eq!(notification.summary, "hello");
        assert_eq!(notification.body, "<b>body</b>");
        assert_eq!(notification.actions[0].label, "Open");
        assert!(!replaced);
        assert!(!suppress);
        assert_eq!(notification.urgency(), Urgency::Normal);

        harness.close().await;
    }

    #[tokio::test]
    async fn a_replacement_reuses_the_id() {
        let harness = Harness::start(NotificationSettings::default());
        let _ = harness.next_notification().await;

        assert_eq!(harness.notify("first", 0, 0).await, 1);
        let _ = received(harness.next_notification().await);

        assert_eq!(harness.notify("second", 1, 0).await, 1);
        let (notification, replaced, _) = received(harness.next_notification().await);
        assert!(replaced);
        assert_eq!(notification.summary, "second");

        harness.close().await;
    }

    #[tokio::test]
    async fn dnd_suppresses_the_popup_and_stores_the_notification() {
        let settings = NotificationSettings {
            dont_disturb: true,
            ..NotificationSettings::default()
        };
        let harness = Harness::start(settings);
        let _ = harness.next_notification().await;

        harness.notify("quiet", 0, 0).await;
        let (_, _, suppress) = received(harness.next_notification().await);
        assert!(suppress);

        harness.close().await;
    }

    #[tokio::test]
    async fn the_dnd_command_emits_a_change() {
        let harness = Harness::start(NotificationSettings::default());
        let _ = harness.next_notification().await;

        harness
            .commands
            .send(NotificationCommand::SetDnd(true))
            .await
            .unwrap();
        assert_eq!(
            harness.next_notification().await,
            NotificationEvent::DndChanged { enabled: true }
        );

        harness.close().await;
    }

    #[tokio::test]
    async fn dismiss_removes_the_notification() {
        let harness = Harness::start(NotificationSettings::default());
        let _ = harness.next_notification().await;
        let id = harness.notify("dismiss me", 0, 0).await;
        let _ = received(harness.next_notification().await);

        harness
            .commands
            .send(NotificationCommand::Dismiss(id))
            .await
            .unwrap();

        assert_eq!(
            harness.next_notification().await,
            NotificationEvent::Closed {
                id,
                reason: ClosedReason::DismissedByUser,
            }
        );

        harness.close().await;
    }

    async fn expect_expired(harness: &Harness, id: u32) {
        match harness.next_notification().await {
            NotificationEvent::Archived(notification) => assert_eq!(notification.id, id),
            other => panic!("expected an archived event, got {other:?}"),
        }
        assert_eq!(
            harness.next_notification().await,
            NotificationEvent::Closed {
                id,
                reason: ClosedReason::Expired,
            }
        );
    }

    async fn expect_silence(harness: &Harness, duration: Duration) {
        let event = tokio::time::timeout(duration, harness.events.recv()).await;
        assert!(event.is_err(), "unexpected event {event:?}");
    }

    async fn send(harness: &Harness, command: NotificationCommand) {
        harness.commands.send(command).await.unwrap();
    }

    #[tokio::test]
    async fn the_timeout_starts_when_the_popup_is_shown() {
        let harness = Harness::start(NotificationSettings::default());
        let _ = harness.next_notification().await;
        let id = harness.notify("short", 0, 20).await;
        let _ = received(harness.next_notification().await);

        expect_silence(&harness, Duration::from_millis(80)).await;
        send(&harness, NotificationCommand::StartTimeout(id)).await;
        expect_expired(&harness, id).await;

        harness.close().await;
    }

    #[tokio::test]
    async fn a_zero_timeout_never_expires() {
        let settings = NotificationSettings {
            default_timeout: Duration::from_millis(10),
            ..NotificationSettings::default()
        };
        let harness = Harness::start(settings);
        let _ = harness.next_notification().await;
        let forever = harness.notify("stays", 0, 0).await;
        let _ = received(harness.next_notification().await);
        send(&harness, NotificationCommand::StartTimeout(forever)).await;
        expect_silence(&harness, Duration::from_millis(80)).await;

        let default = harness.notify("default", 0, -1).await;
        let _ = received(harness.next_notification().await);
        send(&harness, NotificationCommand::StartTimeout(default)).await;
        expect_expired(&harness, default).await;

        harness.close().await;
    }

    #[tokio::test]
    async fn a_paused_timeout_waits_and_then_continues() {
        let harness = Harness::start(NotificationSettings::default());
        let _ = harness.next_notification().await;
        let id = harness.notify("hovered", 0, 60).await;
        let _ = received(harness.next_notification().await);
        send(&harness, NotificationCommand::StartTimeout(id)).await;
        send(&harness, NotificationCommand::PauseTimeout(id)).await;
        expect_silence(&harness, Duration::from_millis(150)).await;

        send(&harness, NotificationCommand::StartTimeout(id)).await;
        expect_expired(&harness, id).await;

        harness.close().await;
    }

    #[tokio::test]
    async fn a_replacement_starts_over_without_the_old_timeout() {
        let harness = Harness::start(NotificationSettings::default());
        let _ = harness.next_notification().await;
        let id = harness.notify("first", 0, 60).await;
        let _ = received(harness.next_notification().await);
        send(&harness, NotificationCommand::StartTimeout(id)).await;

        harness.notify("second", id, 0).await;
        let (_, replaced, _) = received(harness.next_notification().await);
        assert!(replaced);
        expect_silence(&harness, Duration::from_millis(150)).await;

        harness.close().await;
    }

    #[tokio::test]
    async fn replacing_an_expired_notification_takes_it_out_of_the_history() {
        let harness = Harness::start(NotificationSettings::default());
        let _ = harness.next_notification().await;
        let id = harness.notify("first", 0, 1).await;
        let _ = received(harness.next_notification().await);
        send(&harness, NotificationCommand::StartTimeout(id)).await;
        expect_expired(&harness, id).await;

        assert_eq!(harness.notify("second", id, 0).await, id);
        assert_eq!(
            harness.next_notification().await,
            NotificationEvent::Forgotten(id)
        );
        let (_, replaced, _) = received(harness.next_notification().await);
        assert!(!replaced);

        harness.close().await;
    }

    #[tokio::test]
    async fn clearing_dismisses_open_ones_and_empties_the_history() {
        let harness = Harness::start(NotificationSettings::default());
        let _ = harness.next_notification().await;
        let id = harness.notify("open", 0, 0).await;
        let _ = received(harness.next_notification().await);

        send(&harness, NotificationCommand::ClearAll).await;
        assert_eq!(
            harness.next_notification().await,
            NotificationEvent::Closed {
                id,
                reason: ClosedReason::DismissedByUser,
            }
        );
        assert_eq!(
            harness.next_notification().await,
            NotificationEvent::HistoryCleared
        );

        harness.close().await;
    }

    #[tokio::test]
    async fn closing_reports_whether_the_notification_exists() {
        let harness = Harness::start(NotificationSettings::default());
        let _ = harness.next_notification().await;
        let id = harness.notify("close me", 0, 0).await;

        for expected in [true, false] {
            let (reply, response) = oneshot::channel();
            harness
                .requests
                .send(IncomingRequest::Close { id, reply })
                .await
                .unwrap();
            assert_eq!(response.await.unwrap(), expected);
        }

        harness.close().await;
    }

    #[tokio::test]
    async fn open_notifications_are_saved_at_shutdown_and_return_as_history() {
        let harness = Harness::start(NotificationSettings::default());
        let _ = harness.next_notification().await;
        harness.notify("kept", 0, 0).await;
        let path = harness._temp.path().join("state/notifications.json");
        harness.commands.close();
        let Harness { handle, _temp, .. } = harness;
        handle.await.unwrap();

        let mut store = NotificationStore::new();
        persistence::restore(&mut store, persistence::load(&path).unwrap());
        assert_eq!(store.live().count(), 0);
        assert_eq!(store.history()[0].summary, "kept");
    }

    #[tokio::test]
    async fn invoking_an_action_closes_a_non_resident_notification() {
        let harness = Harness::start(NotificationSettings::default());
        let _ = harness.next_notification().await;
        let id = harness.notify("action", 0, 0).await;
        let _ = received(harness.next_notification().await);

        harness
            .commands
            .send(NotificationCommand::Invoke {
                id,
                action: "default".to_string(),
                activation_token: None,
            })
            .await
            .unwrap();

        assert_eq!(
            harness.next_notification().await,
            NotificationEvent::Invoked {
                id,
                action: "default".to_string(),
            }
        );
        assert_eq!(
            harness.next_notification().await,
            NotificationEvent::Closed {
                id,
                reason: ClosedReason::Closed,
            }
        );

        harness.close().await;
    }

    #[tokio::test]
    async fn a_resident_notification_survives_an_action() {
        let harness = Harness::start(NotificationSettings::default());
        let _ = harness.next_notification().await;

        let (reply, response) = oneshot::channel();
        let mut hints = HashMap::new();
        hints.insert(
            crate::notifications::model::HINT_RESIDENT.to_string(),
            zbus::OwnedVariant::from(true),
        );
        harness
            .requests
            .send(IncomingRequest::Notify(NotifyRequest {
                app_name: "test".to_string(),
                replaces_id: 0,
                app_icon: String::new(),
                summary: "resident".to_string(),
                body: String::new(),
                actions: Vec::new(),
                hints,
                expire_timeout: 0,
                reply,
            }))
            .await
            .unwrap();
        let id = response.await.unwrap();
        let _ = received(harness.next_notification().await);

        harness
            .commands
            .send(NotificationCommand::Invoke {
                id,
                action: "default".to_string(),
                activation_token: None,
            })
            .await
            .unwrap();

        assert_eq!(
            harness.next_notification().await,
            NotificationEvent::Invoked {
                id,
                action: "default".to_string(),
            }
        );
        let event = tokio::time::timeout(Duration::from_millis(100), harness.events.recv()).await;
        assert!(event.is_err());

        harness.close().await;
    }
}
