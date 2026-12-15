//! The idle inhibitor service.
//!
//! The service owns the desired active state. It connects a backend, forwards
//! user commands, publishes the state the backend applied, and reconnects after
//! the connection is lost. The state is not persisted: a process restart starts
//! inactive.
//!
//! Only commands change the desired state. It survives losing the inhibitor,
//! whether the connection dropped or the protocol disappeared on a live
//! connection, and is applied again once the inhibitor is available. A command
//! that arrives while the inhibitor is unavailable is rejected and clears the
//! desired state, so the inhibitor does not come back on after the user tried
//! to change it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_channel::Receiver;

use crate::backoff::{Backoff, RetryPolicy};
use crate::event::Emitter;
use crate::idle_inhibit::backend::{IdleInhibitBackend, InhibitBackendEvent};
use crate::idle_inhibit::wayland::WaylandBackend;
use crate::idle_inhibit::IdleInhibitCommand;
use crate::idle_inhibit::IdleInhibitEvent;
use crate::service::seed;

#[derive(Debug, Clone)]
pub struct IdleInhibitServiceConfig {
    pub retry: RetryPolicy,
    /// A connection that lasted this long resets the backoff.
    pub stable_connection: Duration,
}

impl Default for IdleInhibitServiceConfig {
    fn default() -> Self {
        Self {
            retry: RetryPolicy::default(),
            stable_connection: Duration::from_secs(5),
        }
    }
}

pub struct IdleInhibitService {
    backend: Arc<dyn IdleInhibitBackend>,
    config: IdleInhibitServiceConfig,
}

impl IdleInhibitService {
    pub fn from_env() -> Self {
        Self::from_env_with(IdleInhibitServiceConfig::default())
    }

    pub fn from_env_with(config: IdleInhibitServiceConfig) -> Self {
        Self::with_backend(Arc::new(WaylandBackend::new()), config)
    }

    pub fn with_backend(
        backend: Arc<dyn IdleInhibitBackend>,
        config: IdleInhibitServiceConfig,
    ) -> Self {
        Self { backend, config }
    }

    /// Runs until the command receiver closes or the event receiver is dropped.
    pub async fn run(
        self,
        commands: Receiver<IdleInhibitCommand>,
        events: impl Into<Emitter<IdleInhibitEvent>>,
    ) {
        let events = events.into();
        let backend = self.backend;
        let mut backoff = Backoff::new(self.config.retry, seed());
        let mut desired_active = false;

        loop {
            if commands.is_closed() || events.is_closed() {
                return;
            }

            let session = match backend.connect(desired_active) {
                Ok(session) => session,
                Err(error) => {
                    tracing::debug!(
                        backend = backend.name(),
                        %error,
                        "cannot connect the idle inhibitor"
                    );
                    if report_unavailable(&events).await.is_err() {
                        return;
                    }
                    let delay = backoff.next_delay();
                    if wait_or_closed(&commands, &events, delay, &mut desired_active).await {
                        return;
                    }
                    continue;
                }
            };

            let session_events = session.events();
            let connected_at = Instant::now();
            let mut available = false;
            let mut active = false;

            loop {
                tokio::select! {
                    result = commands.recv() => {
                        let Ok(command) = result else {
                            return;
                        };
                        // Toggle flips the desired state, so two quick toggles
                        // cancel out even before the first one is applied.
                        let requested = match command {
                            IdleInhibitCommand::Set(value) => value,
                            IdleInhibitCommand::Toggle => !desired_active,
                        };

                        if !available {
                            desired_active = false;
                            tracing::warn!("the idle inhibitor is unavailable");
                            if events
                                .send(IdleInhibitEvent::Unavailable)
                                .await
                                .is_err()
                            {
                                return;
                            }
                            continue;
                        }

                        desired_active = requested;
                        if let Err(error) = session.set_active(requested) {
                            tracing::warn!(%error, "cannot change the idle inhibitor");
                            break;
                        }
                    }
                    event = session_events.recv() => {
                        match event {
                            Ok(InhibitBackendEvent::Connected {
                                available: connected_available,
                                active: connected_active,
                            }) => {
                                available = connected_available;
                                active = connected_active;
                                if available {
                                    if emit_available(&events, active).await.is_err() {
                                        return;
                                    }
                                } else if report_unavailable(&events).await.is_err() {
                                    return;
                                }
                            }
                            Ok(InhibitBackendEvent::Availability(true)) => {
                                available = true;
                                if emit_available(&events, active).await.is_err() {
                                    return;
                                }
                                if desired_active != active {
                                    if let Err(error) = session.set_active(desired_active) {
                                        tracing::warn!(%error, "cannot restore the idle inhibitor");
                                        break;
                                    }
                                }
                            }
                            Ok(InhibitBackendEvent::Availability(false)) => {
                                available = false;
                                active = false;
                                if report_unavailable(&events).await.is_err() {
                                    return;
                                }
                            }
                            Ok(InhibitBackendEvent::ActiveChanged(value)) => {
                                active = value;
                                if events
                                    .send(IdleInhibitEvent::Changed {
                                        active,
                                    })
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            Ok(InhibitBackendEvent::Lost(reason)) => {
                                tracing::warn!(%reason, "the idle inhibitor connection was lost");
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                }
            }

            drop(session);
            if report_unavailable(&events).await.is_err() {
                return;
            }

            if connected_at.elapsed() >= self.config.stable_connection {
                backoff.reset();
            }
            let delay = backoff.next_delay();
            tracing::debug!(?delay, "reconnecting the idle inhibitor");
            if wait_or_closed(&commands, &events, delay, &mut desired_active).await {
                return;
            }
        }
    }
}

async fn emit_available(events: &Emitter<IdleInhibitEvent>, active: bool) -> Result<(), ()> {
    events
        .send(IdleInhibitEvent::Snapshot {
            available: true,
            active,
        })
        .await
        .map_err(|_| ())
}

async fn report_unavailable(events: &Emitter<IdleInhibitEvent>) -> Result<(), ()> {
    events
        .send(IdleInhibitEvent::Unavailable)
        .await
        .map_err(|_| ())
}

/// Rejects commands while disconnected: each one clears the desired state and
/// reports the inhibitor as unavailable.
async fn wait_or_closed(
    commands: &Receiver<IdleInhibitCommand>,
    events: &Emitter<IdleInhibitEvent>,
    duration: Duration,
    desired_active: &mut bool,
) -> bool {
    let deadline = tokio::time::Instant::now() + duration;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return false,
            result = commands.recv() => {
                match result {
                    Err(_) => return true,
                    Ok(_) => {
                        *desired_active = false;
                        tracing::warn!("the idle inhibitor is unavailable");
                        if events
                            .send(IdleInhibitEvent::Unavailable)
                            .await
                            .is_err()
                        {
                            return true;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;

    use super::*;
    use crate::error::BackendError;
    use crate::event::Event;
    use crate::idle_inhibit::backend::{InhibitBackendEvent, InhibitSession};
    use async_channel::Sender;

    /// Mirrors the Wayland worker: a request is limited by the protocol's
    /// availability, and only a real change is reported as `ActiveChanged`.
    #[derive(Clone)]
    struct FakeSession {
        events: Receiver<InhibitBackendEvent>,
        sender: Sender<InhibitBackendEvent>,
        applied: Arc<Mutex<Vec<bool>>>,
        available: Arc<AtomicBool>,
        active: Arc<AtomicBool>,
        fail: Arc<AtomicBool>,
    }

    impl FakeSession {
        fn new(available: bool, active: bool) -> Self {
            let (sender, events) = async_channel::unbounded();
            Self {
                events,
                sender,
                applied: Arc::new(Mutex::new(Vec::new())),
                available: Arc::new(AtomicBool::new(available)),
                active: Arc::new(AtomicBool::new(active)),
                fail: Arc::new(AtomicBool::new(false)),
            }
        }

        /// The protocol appears or disappears, as the worker reports it.
        fn set_available(&self, available: bool) {
            self.available.store(available, Ordering::SeqCst);
            if !available && self.active.swap(false, Ordering::SeqCst) {
                self.push(InhibitBackendEvent::ActiveChanged(false));
            }
            self.push(InhibitBackendEvent::Availability(available));
        }

        fn push(&self, event: InhibitBackendEvent) {
            let _ = self.sender.try_send(event);
        }

        fn applied(&self) -> Vec<bool> {
            self.applied.lock().unwrap().clone()
        }
    }

    impl InhibitSession for FakeSession {
        fn set_active(&self, active: bool) -> Result<(), BackendError> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(BackendError::Unavailable("connection closed".to_string()));
            }
            self.applied.lock().unwrap().push(active);
            let active = active && self.available.load(Ordering::SeqCst);
            if self.active.swap(active, Ordering::SeqCst) != active {
                self.push(InhibitBackendEvent::ActiveChanged(active));
            }
            Ok(())
        }

        fn events(&self) -> Receiver<InhibitBackendEvent> {
            self.events.clone()
        }
    }

    struct FakeBackend {
        available: AtomicBool,
        failures: AtomicUsize,
        connects: AtomicUsize,
        initial: Mutex<Vec<bool>>,
        sessions: Mutex<Vec<FakeSession>>,
    }

    impl FakeBackend {
        fn new(available: bool) -> Self {
            Self {
                available: AtomicBool::new(available),
                failures: AtomicUsize::new(0),
                connects: AtomicUsize::new(0),
                initial: Mutex::new(Vec::new()),
                sessions: Mutex::new(Vec::new()),
            }
        }

        fn fail_first(&self, count: usize) {
            self.failures.store(count, Ordering::SeqCst);
        }

        fn last_session(&self) -> FakeSession {
            self.sessions
                .lock()
                .unwrap()
                .last()
                .expect("no session was created")
                .clone()
        }

        fn initial_states(&self) -> Vec<bool> {
            self.initial.lock().unwrap().clone()
        }
    }

    impl IdleInhibitBackend for FakeBackend {
        fn name(&self) -> &'static str {
            "fake"
        }

        fn connect(&self, initial_active: bool) -> Result<Box<dyn InhibitSession>, BackendError> {
            let attempt = self.connects.fetch_add(1, Ordering::SeqCst);
            if attempt < self.failures.load(Ordering::SeqCst) {
                return Err(BackendError::Unavailable("not ready".to_string()));
            }

            self.initial.lock().unwrap().push(initial_active);
            let available = self.available.load(Ordering::SeqCst);
            let active = initial_active && available;
            let session = FakeSession::new(available, active);
            session.push(InhibitBackendEvent::Connected { available, active });
            self.sessions.lock().unwrap().push(session.clone());
            Ok(Box::new(session))
        }
    }

    fn service(backend: Arc<FakeBackend>) -> IdleInhibitService {
        IdleInhibitService::with_backend(
            backend,
            IdleInhibitServiceConfig {
                retry: RetryPolicy {
                    initial: Duration::from_millis(5),
                    max: Duration::from_millis(20),
                    jitter: false,
                },
                stable_connection: Duration::from_secs(5),
            },
        )
    }

    fn start(backend: Arc<FakeBackend>) -> (Sender<IdleInhibitCommand>, Receiver<Event>) {
        let (commands, command_rx) = async_channel::unbounded();
        let (events, event_rx) = async_channel::unbounded();
        tokio::spawn(service(backend).run(command_rx, events));
        (commands, event_rx)
    }

    async fn next_event(events: &Receiver<Event>) -> Event {
        tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("no event arrived")
            .expect("the event channel closed")
    }

    async fn next_idle_event(events: &Receiver<Event>) -> IdleInhibitEvent {
        loop {
            match next_event(events).await {
                Event::IdleInhibit(event) => return event,
                _ => continue,
            }
        }
    }

    async fn consume_startup(events: &Receiver<Event>, available: bool) {
        assert_eq!(
            next_idle_event(events).await,
            IdleInhibitEvent::Snapshot {
                available,
                active: false,
            }
        );
    }

    async fn wait_for_connects(backend: &FakeBackend, count: usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while backend.connects.load(Ordering::SeqCst) < count {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the service did not reconnect"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn startup_reports_the_protocol_and_an_inactive_inhibitor() {
        let backend = Arc::new(FakeBackend::new(true));
        let (_commands, events) = start(backend);

        consume_startup(&events, true).await;
    }

    #[tokio::test]
    async fn toggling_creates_and_destroys_the_inhibitor() {
        let backend = Arc::new(FakeBackend::new(true));
        let (commands, events) = start(backend.clone());
        consume_startup(&events, true).await;

        commands.send(IdleInhibitCommand::Toggle).await.unwrap();
        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Changed { active: true }
        );

        commands.send(IdleInhibitCommand::Toggle).await.unwrap();
        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Changed { active: false }
        );

        assert_eq!(backend.last_session().applied(), vec![true, false]);
    }

    #[tokio::test]
    async fn a_missing_protocol_stays_unavailable() {
        let backend = Arc::new(FakeBackend::new(false));
        let (commands, events) = start(backend.clone());

        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Unavailable
        );

        commands.send(IdleInhibitCommand::Set(true)).await.unwrap();
        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Unavailable
        );
        assert!(backend.last_session().applied().is_empty());
    }

    #[tokio::test]
    async fn a_reconnect_reapplies_the_active_state() {
        let backend = Arc::new(FakeBackend::new(true));
        let (commands, events) = start(backend.clone());
        consume_startup(&events, true).await;

        commands.send(IdleInhibitCommand::Set(true)).await.unwrap();
        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Changed { active: true }
        );

        backend
            .last_session()
            .push(InhibitBackendEvent::Lost("compositor exited".to_string()));
        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Unavailable
        );

        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Snapshot {
                available: true,
                active: true,
            }
        );
        assert_eq!(backend.initial_states(), vec![false, true]);
    }

    #[tokio::test]
    async fn a_protocol_that_appears_later_becomes_available() {
        let backend = Arc::new(FakeBackend::new(false));
        let (commands, events) = start(backend.clone());

        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Unavailable
        );

        backend.last_session().set_available(true);
        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Snapshot {
                available: true,
                active: false,
            }
        );

        commands.send(IdleInhibitCommand::Toggle).await.unwrap();
        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Changed { active: true }
        );
    }

    #[tokio::test]
    async fn a_failed_connection_retries_and_reports_unavailable() {
        let backend = Arc::new(FakeBackend::new(true));
        backend.fail_first(1);
        let (_commands, events) = start(backend.clone());

        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Unavailable
        );

        wait_for_connects(&backend, 2).await;
        consume_startup(&events, true).await;
    }

    #[tokio::test]
    async fn two_quick_toggles_cancel_out() {
        let backend = Arc::new(FakeBackend::new(true));
        let (commands, events) = start(backend.clone());
        consume_startup(&events, true).await;

        commands.send(IdleInhibitCommand::Toggle).await.unwrap();
        commands.send(IdleInhibitCommand::Toggle).await.unwrap();
        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Changed { active: true }
        );
        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Changed { active: false }
        );
        assert_eq!(backend.last_session().applied(), vec![true, false]);
    }

    /// Starts a service, turns the inhibitor on, then takes the protocol away.
    async fn start_active_then_lose_the_protocol(
        backend: &Arc<FakeBackend>,
    ) -> (Sender<IdleInhibitCommand>, Receiver<Event>) {
        let (commands, events) = start(backend.clone());
        consume_startup(&events, true).await;
        commands.send(IdleInhibitCommand::Set(true)).await.unwrap();
        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Changed { active: true }
        );

        backend.last_session().set_available(false);
        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Changed { active: false }
        );
        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Unavailable
        );
        (commands, events)
    }

    #[tokio::test]
    async fn a_protocol_that_returns_restores_the_active_state() {
        let backend = Arc::new(FakeBackend::new(true));
        let (_commands, events) = start_active_then_lose_the_protocol(&backend).await;

        backend.last_session().set_available(true);
        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Snapshot {
                available: true,
                active: false,
            }
        );
        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Changed { active: true }
        );
        assert_eq!(backend.connects.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_command_while_unavailable_clears_the_desired_state() {
        let backend = Arc::new(FakeBackend::new(true));
        let (commands, events) = start_active_then_lose_the_protocol(&backend).await;

        commands.send(IdleInhibitCommand::Toggle).await.unwrap();
        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Unavailable
        );

        backend.last_session().set_available(true);
        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Snapshot {
                available: true,
                active: false,
            }
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(backend.last_session().applied(), vec![true]);
    }

    #[tokio::test]
    async fn a_failed_request_reconnects_with_the_desired_state() {
        let backend = Arc::new(FakeBackend::new(true));
        let (commands, events) = start(backend.clone());
        consume_startup(&events, true).await;

        backend.last_session().fail.store(true, Ordering::SeqCst);
        commands.send(IdleInhibitCommand::Set(true)).await.unwrap();
        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Unavailable
        );
        assert_eq!(
            next_idle_event(&events).await,
            IdleInhibitEvent::Snapshot {
                available: true,
                active: true,
            }
        );
        assert_eq!(backend.initial_states(), vec![false, true]);
    }
}
