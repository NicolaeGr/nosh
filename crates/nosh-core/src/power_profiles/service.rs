//! The power profiles service.
//!
//! Subscribes to `power-profiles-daemon`, then reads and publishes a snapshot,
//! and re-reads the daemon on every property change. The daemon is optional:
//! a missing service reports the feature as unavailable and retries with
//! backoff, so the rest of quick settings keeps working.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_channel::Receiver;

use crate::backoff::{Backoff, RetryPolicy};
use crate::event::Emitter;
use crate::power_profiles::backend::{PowerProfilesBackendEvent, PowerProfilesBackendRef};
use crate::power_profiles::dbus::DbusPowerProfilesBackend;
use crate::power_profiles::model::{next_profile, PowerProfilesModel};
use crate::power_profiles::PowerProfileCommand;
use crate::power_profiles::PowerProfilesEvent;
use crate::service::{seed, stop_task, wait_or_closed};

#[derive(Debug, Clone)]
pub struct PowerProfilesServiceConfig {
    pub retry: RetryPolicy,
    /// A connection that lasted this long resets the backoff.
    pub stable_connection: Duration,
}

impl Default for PowerProfilesServiceConfig {
    fn default() -> Self {
        Self {
            retry: RetryPolicy::default(),
            stable_connection: Duration::from_secs(5),
        }
    }
}

pub struct PowerProfilesService {
    backend: PowerProfilesBackendRef,
    config: PowerProfilesServiceConfig,
}

impl PowerProfilesService {
    pub fn from_env() -> Self {
        Self::from_env_with(PowerProfilesServiceConfig::default())
    }

    pub fn from_env_with(config: PowerProfilesServiceConfig) -> Self {
        Self::with_backend(Arc::new(DbusPowerProfilesBackend::new()), config)
    }

    pub fn with_backend(
        backend: PowerProfilesBackendRef,
        config: PowerProfilesServiceConfig,
    ) -> Self {
        Self { backend, config }
    }

    /// Runs until the command receiver closes or the event receiver is dropped.
    pub async fn run(
        self,
        commands: Receiver<PowerProfileCommand>,
        events: impl Into<Emitter<PowerProfilesEvent>>,
    ) {
        let events = events.into();
        let mut backoff = Backoff::new(self.config.retry, seed());

        loop {
            if commands.is_closed() || events.is_closed() {
                return;
            }

            if let Err(error) = self.backend.probe().await {
                tracing::debug!(
                    backend = self.backend.name(),
                    %error,
                    "the power profiles daemon is not available"
                );
                if report_unavailable(&events).await.is_err() {
                    return;
                }
                let delay = backoff.next_delay();
                if wait_or_closed(&commands, delay).await {
                    return;
                }
                continue;
            }

            let (watch_tx, watch_rx) = async_channel::bounded(8);
            let backend = Arc::clone(&self.backend);
            let mut watch = tokio::spawn(async move { backend.watch(watch_tx).await });
            let connected_at = Instant::now();
            // `None` until the first snapshot after the watch is ready.
            let mut state: Option<PowerProfilesModel> = None;

            loop {
                tokio::select! {
                    biased;

                    result = commands.recv() => {
                        let Ok(command) = result else {
                            stop_task(&mut watch).await;
                            return;
                        };
                        self.handle_command(command, state.as_ref()).await;
                    }
                    event = watch_rx.recv() => {
                        let Ok(mut event) = event else {
                            break;
                        };
                        // One read covers every change already queued. A
                        // queued reconnect still makes it a fresh snapshot.
                        while let Ok(queued) = watch_rx.try_recv() {
                            if event == PowerProfilesBackendEvent::Changed {
                                event = queued;
                            }
                        }

                        let model = match self.backend.read().await {
                            Ok(model) => model,
                            Err(error) => {
                                tracing::warn!(
                                    backend = self.backend.name(),
                                    ?event,
                                    %error,
                                    "a power profile read failed"
                                );
                                break;
                            }
                        };
                        let update = match (&event, &state) {
                            (PowerProfilesBackendEvent::Changed, Some(state)) if *state == model => {
                                None
                            }
                            (PowerProfilesBackendEvent::Changed, Some(_)) => {
                                Some(PowerProfilesEvent::Changed(model.clone()))
                            }
                            _ => Some(PowerProfilesEvent::Snapshot(model.clone())),
                        };
                        state = Some(model);
                        if let Some(update) = update {
                            if events.send(update).await.is_err() {
                                stop_task(&mut watch).await;
                                return;
                            }
                        }
                    }
                    result = &mut watch => {
                        match result {
                            Ok(Ok(())) => {
                                tracing::debug!(
                                    backend = self.backend.name(),
                                    "the power profiles watch ended"
                                );
                            }
                            Ok(Err(error)) => {
                                tracing::warn!(
                                    backend = self.backend.name(),
                                    %error,
                                    "the power profiles watch failed"
                                );
                            }
                            Err(error) => {
                                tracing::warn!(
                                    backend = self.backend.name(),
                                    %error,
                                    "the power profiles watch task panicked"
                                );
                            }
                        }
                        break;
                    }
                }
            }

            stop_task(&mut watch).await;
            if report_unavailable(&events).await.is_err() {
                return;
            }

            if connected_at.elapsed() >= self.config.stable_connection {
                backoff.reset();
            }
            let delay = backoff.next_delay();
            tracing::debug!(?delay, "reconnecting the power profiles backend");
            if wait_or_closed(&commands, delay).await {
                return;
            }
        }
    }

    /// Cycle steps from `state`, the model the UI was last sent.
    async fn handle_command(
        &self,
        command: PowerProfileCommand,
        state: Option<&PowerProfilesModel>,
    ) {
        let profile = match command {
            PowerProfileCommand::Set(profile) => profile,
            PowerProfileCommand::Cycle => {
                let Some(state) = state else {
                    tracing::debug!("dropping a power profile cycle before the first read");
                    return;
                };
                match next_profile(&state.active, &state.profiles) {
                    Some(profile) => profile,
                    None => {
                        tracing::debug!("the daemon exposes no power profiles to cycle");
                        return;
                    }
                }
            }
        };

        if let Err(error) = self.backend.set(&profile).await {
            tracing::warn!(
                backend = self.backend.name(),
                profile = %profile,
                %error,
                "setting the power profile failed"
            );
        }
    }
}

async fn report_unavailable(events: &Emitter<PowerProfilesEvent>) -> Result<(), ()> {
    events
        .send(PowerProfilesEvent::Unavailable)
        .await
        .map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use tokio::sync::Mutex;

    use super::*;
    use crate::error::BackendError;
    use crate::event::Event;
    use crate::power_profiles::backend::PowerProfilesBackend;
    use crate::power_profiles::model::{default_profiles, PowerProfile};
    use async_channel::Sender;

    struct FakeBackend {
        probe_result: Result<(), BackendError>,
        hold_watch: bool,
        model: Mutex<PowerProfilesModel>,
        sets: Mutex<Vec<PowerProfile>>,
        events: Mutex<Option<Sender<PowerProfilesBackendEvent>>>,
        probes: AtomicUsize,
        watch_ready: Sender<()>,
        watch_ready_rx: async_channel::Receiver<()>,
    }

    impl FakeBackend {
        fn new(model: PowerProfilesModel) -> Self {
            let (watch_ready, watch_ready_rx) = async_channel::unbounded();
            Self {
                probe_result: Ok(()),
                hold_watch: true,
                model: Mutex::new(model),
                sets: Mutex::new(Vec::new()),
                events: Mutex::new(None),
                probes: AtomicUsize::new(0),
                watch_ready,
                watch_ready_rx,
            }
        }

        async fn set_model(&self, model: PowerProfilesModel) {
            *self.model.lock().await = model;
        }

        async fn push(&self, event: PowerProfilesBackendEvent) {
            let sender = self.events.lock().await.clone();
            if let Some(sender) = sender {
                let _ = sender.send(event).await;
            }
        }

        async fn wait_until_watching(&self) {
            let _ = tokio::time::timeout(Duration::from_secs(1), self.watch_ready_rx.recv()).await;
        }

        async fn sets(&self) -> Vec<PowerProfile> {
            self.sets.lock().await.clone()
        }

        fn arc(self) -> Arc<Self> {
            Arc::new(self)
        }
    }

    #[async_trait]
    impl PowerProfilesBackend for FakeBackend {
        fn name(&self) -> &'static str {
            "fake"
        }

        async fn probe(&self) -> Result<(), BackendError> {
            self.probes.fetch_add(1, Ordering::SeqCst);
            self.probe_result.clone()
        }

        async fn read(&self) -> Result<PowerProfilesModel, BackendError> {
            Ok(self.model.lock().await.clone())
        }

        async fn set(&self, profile: &PowerProfile) -> Result<(), BackendError> {
            self.sets.lock().await.push(profile.clone());
            Ok(())
        }

        async fn watch(
            &self,
            events: Sender<PowerProfilesBackendEvent>,
        ) -> Result<(), BackendError> {
            *self.events.lock().await = Some(events.clone());
            let _ = events.send(PowerProfilesBackendEvent::Ready).await;
            let _ = self.watch_ready.send(()).await;
            if self.hold_watch {
                std::future::pending::<()>().await;
            }
            Ok(())
        }
    }

    fn model(active: PowerProfile) -> PowerProfilesModel {
        PowerProfilesModel {
            active,
            profiles: default_profiles(),
            degraded: None,
        }
    }

    fn service(backend: Arc<FakeBackend>) -> PowerProfilesService {
        PowerProfilesService::with_backend(
            backend as PowerProfilesBackendRef,
            PowerProfilesServiceConfig {
                retry: RetryPolicy {
                    initial: Duration::from_millis(10),
                    max: Duration::from_millis(50),
                    jitter: false,
                },
                stable_connection: Duration::from_secs(5),
            },
        )
    }

    fn start(
        service: PowerProfilesService,
    ) -> (
        async_channel::Sender<PowerProfileCommand>,
        async_channel::Receiver<Event>,
    ) {
        let (commands, command_rx) = async_channel::unbounded();
        let (events, event_rx) = async_channel::unbounded();
        tokio::spawn(service.run(command_rx, events));
        (commands, event_rx)
    }

    async fn next_event(events: &async_channel::Receiver<Event>) -> Event {
        tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("no event arrived")
            .expect("the event channel closed")
    }

    async fn next_power_event(events: &async_channel::Receiver<Event>) -> PowerProfilesEvent {
        loop {
            match next_event(events).await {
                Event::PowerProfiles(event) => return event,
                _ => continue,
            }
        }
    }

    #[tokio::test]
    async fn startup_emits_a_snapshot() {
        let backend = FakeBackend::new(model(PowerProfile::Balanced)).arc();
        let (_commands, events) = start(service(backend));

        let model = match next_power_event(&events).await {
            PowerProfilesEvent::Snapshot(model) => model,
            other => panic!("expected a snapshot, got {other:?}"),
        };
        assert_eq!(model.active, PowerProfile::Balanced);
        assert_eq!(model.profiles, default_profiles());
    }

    #[tokio::test]
    async fn a_property_change_emits_the_new_model() {
        let backend = FakeBackend::new(model(PowerProfile::Balanced)).arc();
        let (_commands, events) = start(service(Arc::clone(&backend)));

        let _ = next_power_event(&events).await;
        backend.wait_until_watching().await;

        backend.set_model(model(PowerProfile::Performance)).await;
        backend.push(PowerProfilesBackendEvent::Changed).await;

        let model = match next_power_event(&events).await {
            PowerProfilesEvent::Changed(model) => model,
            other => panic!("expected a changed event, got {other:?}"),
        };
        assert_eq!(model.active, PowerProfile::Performance);
    }

    #[tokio::test]
    async fn a_set_command_reaches_the_backend() {
        let backend = FakeBackend::new(model(PowerProfile::Balanced)).arc();
        let (commands, events) = start(service(Arc::clone(&backend)));

        let _ = next_power_event(&events).await;
        backend.wait_until_watching().await;

        commands
            .send(PowerProfileCommand::Set(PowerProfile::Performance))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(backend.sets().await, vec![PowerProfile::Performance]);
    }

    #[tokio::test]
    async fn a_cycle_command_sets_the_next_profile() {
        let backend = FakeBackend::new(model(PowerProfile::PowerSaver)).arc();
        let (commands, events) = start(service(Arc::clone(&backend)));

        let _ = next_power_event(&events).await;
        backend.wait_until_watching().await;

        commands.send(PowerProfileCommand::Cycle).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(backend.sets().await, vec![PowerProfile::Balanced]);
    }

    #[tokio::test]
    async fn a_missing_daemon_reports_unavailable_and_retries() {
        let mut fake = FakeBackend::new(model(PowerProfile::Balanced));
        fake.probe_result = Err(BackendError::Unavailable("no daemon".to_string()));
        let backend = fake.arc();
        let (commands, events) = start(service(Arc::clone(&backend)));

        assert!(matches!(
            next_power_event(&events).await,
            PowerProfilesEvent::Unavailable
        ));

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(backend.probes.load(Ordering::SeqCst) > 1);

        drop(commands);
    }

    #[tokio::test]
    async fn a_cycle_steps_from_the_state_the_ui_was_sent() {
        let backend = FakeBackend::new(model(PowerProfile::PowerSaver)).arc();
        let (commands, events) = start(service(Arc::clone(&backend)));

        let _ = next_power_event(&events).await;
        backend.wait_until_watching().await;

        // A change the daemon has not announced yet does not move the cycle.
        backend.set_model(model(PowerProfile::Performance)).await;
        commands.send(PowerProfileCommand::Cycle).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(backend.sets().await, vec![PowerProfile::Balanced]);
    }

    #[tokio::test]
    async fn an_unchanged_read_sends_nothing() {
        let backend = FakeBackend::new(model(PowerProfile::Balanced)).arc();
        let (_commands, events) = start(service(Arc::clone(&backend)));

        let _ = next_power_event(&events).await;
        backend.wait_until_watching().await;
        backend.push(PowerProfilesBackendEvent::Changed).await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert!(events.try_recv().is_err(), "an unchanged model was sent");
    }
}
