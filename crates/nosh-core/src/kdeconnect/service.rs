//! The KDE Connect service.
//!
//! Power saving rules:
//!
//! - No polling, also not for a daemon that is not running.
//! - The daemon is never started on the shell's own account, since it keeps a
//!   network listener and the phone's radio busy. Only `Start` starts it.
//! - Signal bursts are collapsed into one read. Battery and mobile network
//!   reports carry their values and need no read at all.
//! - Devices that are not paired are read only while the dropdown is open.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_channel::Receiver;
use tokio::task::{JoinError, JoinHandle, JoinSet};
use tokio::time::Instant;

use crate::backoff::{Backoff, RetryPolicy};
use crate::error::BackendError;
use crate::event::Emitter;
use crate::kdeconnect::backend::{KdeConnectBackendEvent, KdeConnectBackendRef, Presence};
use crate::kdeconnect::dbus::KdeConnectDbusBackend;
use crate::kdeconnect::model::{
    Cellular, DaemonState, DeviceBattery, KdeConnectCommand, KdeConnectDevice, KdeConnectEvent,
    KdeConnectModel,
};
use crate::service::{seed, stop_task, wait_or_closed};

/// A start was asked for and the bus still knows no daemon.
const NOT_FOUND: &str = "KDE Connect was not found. Click the toggle again after installing it.";

#[derive(Debug, Clone)]
pub struct KdeConnectServiceConfig {
    pub retry: RetryPolicy,
    /// A connection that lasted this long resets the backoff.
    pub stable_connection: Duration,
    /// Signal bursts inside this window collapse into one read.
    pub debounce: Duration,
}

impl Default for KdeConnectServiceConfig {
    fn default() -> Self {
        Self {
            retry: RetryPolicy::default(),
            stable_connection: Duration::from_secs(5),
            debounce: Duration::from_millis(250),
        }
    }
}

pub struct KdeConnectService {
    backend: KdeConnectBackendRef,
    config: KdeConnectServiceConfig,
}

impl KdeConnectService {
    pub fn from_env_with(config: KdeConnectServiceConfig) -> Self {
        Self::with_backend(Arc::new(KdeConnectDbusBackend::new()), config)
    }

    pub fn with_backend(backend: KdeConnectBackendRef, config: KdeConnectServiceConfig) -> Self {
        Self { backend, config }
    }

    /// Runs until the command receiver closes or the event receiver is dropped.
    pub async fn run(
        self,
        commands: Receiver<KdeConnectCommand>,
        events: impl Into<Emitter<KdeConnectEvent>>,
    ) {
        let mut output = Output {
            events: events.into(),
            sent: None,
            details: false,
        };
        let mut backoff = Backoff::new(self.config.retry, seed());

        loop {
            match self.wait_running(&commands, &mut output).await {
                Ok(()) => {}
                Err(Stop::Closed) => return,
                Err(Stop::Lost) => {
                    if wait_or_closed(&commands, backoff.next_delay()).await {
                        return;
                    }
                    continue;
                }
            }

            let connected_at = Instant::now();
            if self.run_session(&commands, &mut output).await == Stop::Closed {
                return;
            }
            if connected_at.elapsed() >= self.config.stable_connection {
                backoff.reset();
            }
            // A daemon that quit is waited for without a delay. One that runs
            // but cannot be read is retried later.
            if matches!(self.backend.presence().await, Ok(Presence::Running))
                && wait_or_closed(&commands, backoff.next_delay()).await
            {
                return;
            }
        }
    }

    /// Shows whether the daemon is installed, and starts it on request.
    /// Returns once it runs.
    async fn wait_running(
        &self,
        commands: &Receiver<KdeConnectCommand>,
        output: &mut Output,
    ) -> Result<(), Stop> {
        let mut idle = match self.backend.presence().await {
            Ok(Presence::Running) => return Ok(()),
            Ok(Presence::Installed) => DaemonState::Stopped,
            Ok(Presence::Missing) => DaemonState::Missing,
            Err(error) => {
                tracing::debug!(%error, "the session bus is not available");
                output.show(daemon_only(DaemonState::Missing)).await?;
                return Err(Stop::Lost);
            }
        };
        output.show(daemon_only(idle)).await?;

        let running = self.backend.wait_running();
        tokio::pin!(running);
        let mut start: Option<JoinHandle<Result<(), BackendError>>> = None;
        let stop = loop {
            tokio::select! {
                result = &mut running => match result {
                    Ok(()) => break Ok(()),
                    Err(error) => {
                        tracing::debug!(%error, "waiting for kdeconnectd failed");
                        break Err(Stop::Lost);
                    }
                },
                command = commands.recv() => match command {
                    Err(_) => break Err(Stop::Closed),
                    Ok(KdeConnectCommand::Start) if start.is_none() => {
                        if idle == DaemonState::Missing {
                            match self.recheck().await {
                                Some(Presence::Running) => continue,
                                Some(Presence::Installed) => idle = DaemonState::Stopped,
                                Some(Presence::Missing) | None => {
                                    output.fail(NOT_FOUND.to_string()).await?;
                                    continue;
                                }
                            }
                        }
                        let backend = Arc::clone(&self.backend);
                        start = Some(tokio::spawn(async move { backend.start().await }));
                        output.show(daemon_only(DaemonState::Starting)).await?;
                    }
                    // Installing KDE Connect sends no signal, so opening the
                    // dropdown checks again.
                    Ok(KdeConnectCommand::SetDetails(details)) => {
                        output.details = details;
                        if !details || start.is_some() {
                            continue;
                        }
                        if let Ok(presence) = self.backend.presence().await {
                            idle = match presence {
                                Presence::Missing => DaemonState::Missing,
                                Presence::Installed | Presence::Running => DaemonState::Stopped,
                            };
                            output.show(daemon_only(idle)).await?;
                        }
                    }
                    Ok(command) => tracing::debug!(?command, "kdeconnectd is not running"),
                },
                Some(result) = join_start(&mut start) => {
                    start = None;
                    let failure = match result {
                        Ok(Ok(())) => continue,
                        Ok(Err(error)) => error,
                        Err(error) => BackendError::Message(error.to_string()),
                    };
                    output.fail(failure.to_string()).await?;
                    output.show(daemon_only(idle)).await?;
                }
            }
        };
        if let Some(start) = &mut start {
            stop_task(start).await;
        }
        stop
    }

    /// The bus reads its service files only at startup and on a reload, so a
    /// daemon installed since then shows up only after one. Only on a click,
    /// since a reload makes the bus read every service file.
    async fn recheck(&self) -> Option<Presence> {
        if let Err(error) = self.backend.reload().await {
            tracing::debug!(%error, "reloading the session bus configuration failed");
        }
        self.backend.presence().await.ok()
    }

    async fn run_session(
        &self,
        commands: &Receiver<KdeConnectCommand>,
        output: &mut Output,
    ) -> Stop {
        let (watch_tx, watch_rx) = async_channel::bounded(16);
        let backend = Arc::clone(&self.backend);
        let mut watch = tokio::spawn(async move { backend.watch(watch_tx).await });
        let mut session = Session {
            backend: &self.backend,
            config: &self.config,
            output,
            state: None,
            refresh_at: None,
            mounting: HashSet::new(),
            mounts: JoinSet::new(),
            cancelled: HashSet::new(),
        };

        let stop = loop {
            let result = tokio::select! {
                command = commands.recv() => match command {
                    Ok(command) => session.command(command).await,
                    Err(_) => Err(Stop::Closed),
                },
                event = watch_rx.recv() => match event {
                    Ok(event) => session.backend_event(event).await,
                    Err(_) => Err(Stop::Lost),
                },
                Some(result) = session.mounts.join_next() => session.mounted(result).await,
                () = sleep_until(session.refresh_at) => session.refresh().await,
            };
            if let Err(stop) = result {
                break stop;
            }
        };

        if watch.is_finished() {
            if let Ok(Err(error)) = (&mut watch).await {
                tracing::debug!(%error, "the KDE Connect watch ended");
            }
        } else {
            stop_task(&mut watch).await;
        }
        stop
    }
}

async fn join_start(
    start: &mut Option<JoinHandle<Result<(), BackendError>>>,
) -> Option<Result<Result<(), BackendError>, JoinError>> {
    match start {
        Some(task) => Some(task.await),
        None => std::future::pending().await,
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn daemon_only(daemon: DaemonState) -> KdeConnectModel {
    KdeConnectModel {
        daemon,
        devices: Vec::new(),
    }
}

/// Why a phase of the service ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// The UI is gone: stop for good.
    Closed,
    /// The daemon or the bus is gone or unreadable: report and wait again.
    Lost,
}

/// The event channel and what the UI last got, across daemon restarts.
struct Output {
    events: Emitter<KdeConnectEvent>,
    sent: Option<KdeConnectModel>,
    /// Whether the dropdown is open, so reads include devices that are not
    /// paired. Kept while the daemon is down, since the dropdown can open
    /// before it starts.
    details: bool,
}

impl Output {
    async fn send(&self, event: KdeConnectEvent) -> Result<(), Stop> {
        self.events.send(event).await.map_err(|_| Stop::Closed)
    }

    /// Sends the model when it differs from the last one.
    async fn show(&mut self, model: KdeConnectModel) -> Result<(), Stop> {
        let event = match &self.sent {
            None => KdeConnectEvent::Snapshot(model.clone()),
            Some(sent) if *sent != model => KdeConnectEvent::Changed(model.clone()),
            Some(_) => return Ok(()),
        };
        self.sent = Some(model);
        self.send(event).await
    }

    /// Sends the last model again, for a switch that moved ahead of the
    /// daemon.
    async fn repeat(&self) -> Result<(), Stop> {
        match &self.sent {
            Some(sent) => self.send(KdeConnectEvent::Changed(sent.clone())).await,
            None => Ok(()),
        }
    }

    async fn fail(&self, message: String) -> Result<(), Stop> {
        tracing::warn!(error = %message, "a KDE Connect action failed");
        self.send(KdeConnectEvent::OperationFailed(message)).await
    }
}

/// The state of one run of the daemon.
struct Session<'a> {
    backend: &'a KdeConnectBackendRef,
    config: &'a KdeConnectServiceConfig,
    output: &'a mut Output,
    /// The last read, with the shell's own activity. `None` until the first.
    state: Option<KdeConnectModel>,
    refresh_at: Option<Instant>,
    /// Devices whose files are being mounted.
    mounting: HashSet<String>,
    mounts: JoinSet<(String, Result<String, BackendError>)>,
    /// Devices whose pairing the user cancelled. The daemon reports a cancel
    /// as a failure, in a translated message.
    cancelled: HashSet<String>,
}

impl Session<'_> {
    fn name(&self, device: &str) -> Option<String> {
        Some(self.state.as_ref()?.device(device)?.name.clone())
    }

    async fn fail(&self, device: Option<&str>, error: BackendError) -> Result<(), Stop> {
        let message = match device.and_then(|device| self.name(device)) {
            Some(name) => format!("{name}: {error}"),
            None => error.to_string(),
        };
        self.output.fail(message).await
    }

    /// Adds what the shell itself is doing.
    fn decorate(&self, model: &mut KdeConnectModel) {
        for device in &mut model.devices {
            device.mounting = self.mounting.contains(&device.id);
        }
    }

    async fn show(&mut self) -> Result<(), Stop> {
        let Some(mut state) = self.state.take() else {
            return Ok(());
        };
        self.decorate(&mut state);
        self.state = Some(state.clone());
        self.output.show(state).await
    }

    fn refresh_soon(&mut self) {
        self.refresh_at
            .get_or_insert_with(|| Instant::now() + self.config.debounce);
    }

    async fn refresh(&mut self) -> Result<(), Stop> {
        self.refresh_at = None;
        match self.backend.read(self.output.details).await {
            Ok(model) => {
                self.state = Some(model);
                self.show().await
            }
            Err(error) => {
                tracing::warn!(%error, "a KDE Connect read failed");
                Err(Stop::Lost)
            }
        }
    }

    async fn backend_event(&mut self, event: KdeConnectBackendEvent) -> Result<(), Stop> {
        match event {
            KdeConnectBackendEvent::Ready => self.refresh().await,
            KdeConnectBackendEvent::Changed => {
                self.refresh_soon();
                Ok(())
            }
            KdeConnectBackendEvent::Battery {
                device,
                charge,
                charging,
            } => {
                let battery = DeviceBattery::from_report(charge, charging);
                self.patch(&device, |device| device.battery = battery).await
            }
            KdeConnectBackendEvent::Cellular {
                device,
                network,
                strength,
            } => {
                let cellular = Cellular::from_report(&network, strength);
                self.patch(&device, |device| device.cellular = cellular)
                    .await
            }
            KdeConnectBackendEvent::PairingFailed { device, message } => {
                self.refresh_soon();
                if self.cancelled.remove(&device) {
                    return Ok(());
                }
                // Some messages already start with the name.
                let message = match self.name(&device) {
                    Some(name) if !message.starts_with(&name) => format!("{name}: {message}"),
                    _ => message,
                };
                self.output.fail(message).await
            }
        }
    }

    /// Changes one shown device without a read. A report for a device that is
    /// not shown waits for the read its plugin change starts.
    async fn patch(
        &mut self,
        id: &str,
        change: impl FnOnce(&mut KdeConnectDevice),
    ) -> Result<(), Stop> {
        let device = self
            .state
            .as_mut()
            .and_then(|state| state.devices.iter_mut().find(|device| device.id == id))
            .filter(|device| device.is_connected());
        let Some(device) = device else {
            return Ok(());
        };
        change(device);
        self.show().await
    }

    async fn command(&mut self, command: KdeConnectCommand) -> Result<(), Stop> {
        let backend = Arc::clone(self.backend);
        let (device, result) = match command {
            KdeConnectCommand::Start => return Ok(()),
            KdeConnectCommand::SetDetails(details) => {
                self.output.details = details;
                return self.refresh().await;
            }
            KdeConnectCommand::Discover => (None, backend.discover().await),
            KdeConnectCommand::RequestPairing(device) => {
                let result = backend.request_pairing(&device).await;
                (Some(device), result)
            }
            KdeConnectCommand::AcceptPairing(device) => {
                let result = backend.accept_pairing(&device).await;
                (Some(device), result)
            }
            KdeConnectCommand::CancelPairing(device) => return self.cancel_pairing(device).await,
            KdeConnectCommand::Unpair(device) => {
                let result = backend.unpair(&device).await;
                (Some(device), result)
            }
            KdeConnectCommand::Ring(device) => {
                let result = backend.ring(&device).await;
                (Some(device), result)
            }
            KdeConnectCommand::SendClipboard(device) => {
                let result = backend.send_clipboard(&device).await;
                (Some(device), result)
            }
            KdeConnectCommand::Browse(device) => return self.browse(device).await,
            KdeConnectCommand::SetPlugin {
                device,
                plugin,
                enabled,
            } => {
                let result = backend.set_plugin(&device, plugin, enabled).await;
                if result.is_err() {
                    // Take back the switch that moved on the click.
                    self.output.repeat().await?;
                }
                (Some(device), result)
            }
        };
        match result {
            Ok(()) => Ok(()),
            Err(error) => self.fail(device.as_deref(), error).await,
        }
    }

    async fn cancel_pairing(&mut self, device: String) -> Result<(), Stop> {
        let pending = self
            .state
            .as_ref()
            .and_then(|state| state.device(&device))
            .is_some_and(|device| device.pair_state.is_pending());
        if !pending {
            return Ok(());
        }
        self.cancelled.insert(device.clone());
        if let Err(error) = self.backend.cancel_pairing(&device).await {
            self.cancelled.remove(&device);
            return self.fail(Some(&device), error).await;
        }
        Ok(())
    }

    async fn browse(&mut self, device: String) -> Result<(), Stop> {
        if !self.mounting.insert(device.clone()) {
            return Ok(());
        }
        let backend = Arc::clone(self.backend);
        self.mounts.spawn(async move {
            let result = backend.mount(&device).await;
            (device, result)
        });
        self.show().await
    }

    async fn mounted(
        &mut self,
        result: Result<(String, Result<String, BackendError>), JoinError>,
    ) -> Result<(), Stop> {
        let (device, result) = match result {
            Ok(finished) => finished,
            Err(error) => {
                tracing::error!(%error, "a KDE Connect mount task panicked");
                return Err(Stop::Lost);
            }
        };
        self.mounting.remove(&device);
        match result {
            Ok(path) => self.output.send(KdeConnectEvent::FilesReady(path)).await?,
            Err(error) => self.fail(Some(&device), error).await?,
        }
        self.show().await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_channel::Sender;
    use async_trait::async_trait;
    use tokio::sync::Notify;

    use super::*;
    use crate::event::Event;
    use crate::kdeconnect::backend::KdeConnectBackend;
    use crate::kdeconnect::model::{PairState, Plugin};

    const PHONE: &str = "phone";

    #[derive(Default)]
    struct FakeBackend {
        presence: Mutex<Option<Presence>>,
        /// Wakes `wait_running`.
        started: Notify,
        model: Mutex<KdeConnectModel>,
        calls: Mutex<Vec<String>>,
        events: Mutex<Option<Sender<KdeConnectBackendEvent>>>,
        refuse: bool,
        /// What the bus finds after a reload, as when KDE Connect was
        /// installed while the shell ran.
        after_reload: Option<Presence>,
    }

    impl FakeBackend {
        fn record(&self, call: impl Into<String>) {
            self.calls.lock().unwrap().push(call.into());
        }

        fn count(&self, call: &str) -> usize {
            let calls = self.calls.lock().unwrap();
            calls.iter().filter(|name| *name == call).count()
        }

        async fn send(&self, event: KdeConnectBackendEvent) {
            let events = self.events.lock().unwrap().clone().unwrap();
            events.send(event).await.unwrap();
        }

        fn result(&self) -> Result<(), BackendError> {
            if self.refuse {
                Err(BackendError::Message("refused".to_string()))
            } else {
                Ok(())
            }
        }
    }

    #[async_trait]
    impl KdeConnectBackend for FakeBackend {
        fn name(&self) -> &'static str {
            "fake"
        }

        async fn presence(&self) -> Result<Presence, BackendError> {
            Ok(self.presence.lock().unwrap().unwrap_or(Presence::Running))
        }

        async fn wait_running(&self) -> Result<(), BackendError> {
            if self.presence().await? != Presence::Running {
                self.started.notified().await;
            }
            Ok(())
        }

        async fn reload(&self) -> Result<(), BackendError> {
            self.record("reload");
            if let Some(presence) = self.after_reload {
                *self.presence.lock().unwrap() = Some(presence);
            }
            Ok(())
        }

        async fn start(&self) -> Result<(), BackendError> {
            self.record("start");
            // The daemon takes a moment to claim its name.
            tokio::time::sleep(Duration::from_secs(1)).await;
            self.result()?;
            *self.presence.lock().unwrap() = Some(Presence::Running);
            self.started.notify_one();
            Ok(())
        }

        async fn read(&self, nearby: bool) -> Result<KdeConnectModel, BackendError> {
            self.record(if nearby { "read nearby" } else { "read" });
            let mut model = self.model.lock().unwrap().clone();
            model
                .devices
                .retain(|device| nearby || device.pair_state != PairState::NotPaired);
            Ok(model)
        }

        async fn discover(&self) -> Result<(), BackendError> {
            self.record("discover");
            Ok(())
        }

        async fn request_pairing(&self, _device: &str) -> Result<(), BackendError> {
            self.record("request pairing");
            Ok(())
        }

        async fn accept_pairing(&self, _device: &str) -> Result<(), BackendError> {
            Ok(())
        }

        async fn cancel_pairing(&self, device: &str) -> Result<(), BackendError> {
            self.record("cancel pairing");
            // The daemon reports its own cancel as a failure.
            self.send(KdeConnectBackendEvent::PairingFailed {
                device: device.to_string(),
                message: "Cancelled by user".to_string(),
            })
            .await;
            Ok(())
        }

        async fn unpair(&self, _device: &str) -> Result<(), BackendError> {
            Ok(())
        }

        async fn ring(&self, _device: &str) -> Result<(), BackendError> {
            self.record("ring");
            self.result()
        }

        async fn send_clipboard(&self, _device: &str) -> Result<(), BackendError> {
            Ok(())
        }

        async fn mount(&self, _device: &str) -> Result<String, BackendError> {
            tokio::time::sleep(Duration::from_secs(3)).await;
            Ok("/run/user/1000/phone".to_string())
        }

        async fn set_plugin(
            &self,
            _device: &str,
            _plugin: Plugin,
            _enabled: bool,
        ) -> Result<(), BackendError> {
            self.result()
        }

        async fn watch(&self, events: Sender<KdeConnectBackendEvent>) -> Result<(), BackendError> {
            *self.events.lock().unwrap() = Some(events.clone());
            let _ = events.send(KdeConnectBackendEvent::Ready).await;
            std::future::pending().await
        }
    }

    struct Harness {
        backend: Arc<FakeBackend>,
        commands: Sender<KdeConnectCommand>,
        events: Receiver<Event>,
    }

    impl Harness {
        /// Starts with a connected phone and a laptop that is not paired.
        async fn start(backend: FakeBackend) -> Self {
            *backend.model.lock().unwrap() = KdeConnectModel {
                daemon: DaemonState::Running,
                devices: vec![
                    KdeConnectDevice {
                        id: PHONE.to_string(),
                        name: "Pixel".to_string(),
                        reachable: true,
                        pair_state: PairState::Paired,
                        ..KdeConnectDevice::default()
                    },
                    KdeConnectDevice {
                        id: "laptop".to_string(),
                        name: "Laptop".to_string(),
                        reachable: true,
                        ..KdeConnectDevice::default()
                    },
                ],
            };
            let backend = Arc::new(backend);
            let service = KdeConnectService::with_backend(
                Arc::clone(&backend) as KdeConnectBackendRef,
                KdeConnectServiceConfig::default(),
            );
            let (commands, command_rx) = async_channel::unbounded();
            let (event_tx, events) = async_channel::unbounded();
            tokio::spawn(service.run(command_rx, event_tx));
            let harness = Self {
                backend,
                commands,
                events,
            };
            assert!(matches!(harness.next().await, KdeConnectEvent::Snapshot(_)));
            harness
        }

        async fn send(&self, command: KdeConnectCommand) {
            self.commands.send(command).await.unwrap();
        }

        async fn next(&self) -> KdeConnectEvent {
            match self.events.recv().await.unwrap() {
                Event::KdeConnect(event) => event,
                other => panic!("unexpected event: {other:?}"),
            }
        }

        async fn until(&self, done: impl Fn(&KdeConnectModel) -> bool) -> KdeConnectModel {
            loop {
                if let KdeConnectEvent::Changed(model) = self.next().await {
                    if done(&model) {
                        return model;
                    }
                }
            }
        }

        /// Lets every queued event and timer run.
        async fn settle(&self) {
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_daemon_starts_only_on_request() {
        let backend = FakeBackend::default();
        *backend.presence.lock().unwrap() = Some(Presence::Installed);
        let harness = Harness::start(backend).await;
        harness.settle().await;
        assert_eq!(harness.backend.count("start"), 0);
        assert_eq!(harness.backend.count("read"), 0);

        harness.send(KdeConnectCommand::Start).await;
        harness
            .until(|model| model.daemon == DaemonState::Starting)
            .await;
        let model = harness.until(|model| model.is_running()).await;
        assert_eq!(model.devices.len(), 1, "strangers stay hidden");
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropdown_opened_before_the_start_shows_strangers() {
        let backend = FakeBackend::default();
        *backend.presence.lock().unwrap() = Some(Presence::Installed);
        let harness = Harness::start(backend).await;
        harness.send(KdeConnectCommand::Start).await;
        harness.send(KdeConnectCommand::SetDetails(true)).await;
        let model = harness.until(|model| model.is_running()).await;
        assert_eq!(model.devices.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn an_install_while_running_is_found_on_a_click() {
        let backend = FakeBackend {
            after_reload: Some(Presence::Installed),
            ..FakeBackend::default()
        };
        *backend.presence.lock().unwrap() = Some(Presence::Missing);
        let harness = Harness::start(backend).await;
        harness.settle().await;
        assert_eq!(harness.backend.count("reload"), 0, "no reload unasked");

        harness.send(KdeConnectCommand::Start).await;
        harness
            .until(|model| model.daemon == DaemonState::Starting)
            .await;
        harness.until(|model| model.is_running()).await;
        assert_eq!(harness.backend.count("reload"), 1);
        assert_eq!(harness.backend.count("start"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_click_without_an_install_says_so() {
        let backend = FakeBackend::default();
        *backend.presence.lock().unwrap() = Some(Presence::Missing);
        let harness = Harness::start(backend).await;
        harness.send(KdeConnectCommand::Start).await;
        assert_eq!(
            harness.next().await,
            KdeConnectEvent::OperationFailed(NOT_FOUND.to_string())
        );
        assert_eq!(harness.backend.count("start"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_start_goes_back_to_stopped() {
        let backend = FakeBackend {
            refuse: true,
            ..FakeBackend::default()
        };
        *backend.presence.lock().unwrap() = Some(Presence::Installed);
        let harness = Harness::start(backend).await;
        harness.send(KdeConnectCommand::Start).await;
        harness
            .until(|model| model.daemon == DaemonState::Starting)
            .await;
        assert_eq!(
            harness.next().await,
            KdeConnectEvent::OperationFailed("refused".to_string())
        );
        harness
            .until(|model| model.daemon == DaemonState::Stopped)
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_battery_report_costs_no_read() {
        let harness = Harness::start(FakeBackend::default()).await;
        harness
            .backend
            .send(KdeConnectBackendEvent::Battery {
                device: PHONE.to_string(),
                charge: 42,
                charging: true,
            })
            .await;
        let model = harness
            .until(|model| model.device(PHONE).unwrap().battery.is_some())
            .await;
        assert_eq!(model.device(PHONE).unwrap().status(), "Connected · 42%");
        assert_eq!(harness.backend.count("read"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_signal_burst_costs_one_read() {
        let harness = Harness::start(FakeBackend::default()).await;
        for _ in 0..5 {
            harness.backend.send(KdeConnectBackendEvent::Changed).await;
        }
        harness.settle().await;
        assert_eq!(harness.backend.count("read"), 2);
        assert!(harness.events.is_empty(), "nothing changed");
    }

    #[tokio::test(start_paused = true)]
    async fn the_dropdown_shows_strangers() {
        let harness = Harness::start(FakeBackend::default()).await;
        harness.send(KdeConnectCommand::SetDetails(true)).await;
        harness.until(|model| model.devices.len() == 2).await;
        harness.send(KdeConnectCommand::SetDetails(false)).await;
        harness.until(|model| model.devices.len() == 1).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_pairing_is_no_failure() {
        let harness = Harness::start(FakeBackend::default()).await;
        harness.backend.model.lock().unwrap().devices[1].pair_state = PairState::Requested;
        harness.send(KdeConnectCommand::SetDetails(true)).await;
        harness.until(|model| model.devices.len() == 2).await;

        harness
            .send(KdeConnectCommand::CancelPairing("laptop".to_string()))
            .await;
        harness.settle().await;
        assert_eq!(harness.backend.count("cancel pairing"), 1);
        while let Ok(Event::KdeConnect(event)) = harness.events.try_recv() {
            assert!(matches!(event, KdeConnectEvent::Changed(_)), "{event:?}");
        }

        // A refusal from the other side still shows.
        harness
            .backend
            .send(KdeConnectBackendEvent::PairingFailed {
                device: "laptop".to_string(),
                message: "Canceled by other peer".to_string(),
            })
            .await;
        assert_eq!(
            harness.next().await,
            KdeConnectEvent::OperationFailed("Laptop: Canceled by other peer".to_string())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn browsing_reports_the_mounted_files() {
        let harness = Harness::start(FakeBackend::default()).await;
        harness
            .send(KdeConnectCommand::Browse(PHONE.to_string()))
            .await;
        harness
            .until(|model| model.device(PHONE).unwrap().mounting)
            .await;
        assert_eq!(
            harness.next().await,
            KdeConnectEvent::FilesReady("/run/user/1000/phone".to_string())
        );
        harness
            .until(|model| !model.device(PHONE).unwrap().mounting)
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_switch_reports_the_unchanged_state() {
        let harness = Harness::start(FakeBackend {
            refuse: true,
            ..FakeBackend::default()
        })
        .await;
        harness
            .send(KdeConnectCommand::SetPlugin {
                device: PHONE.to_string(),
                plugin: Plugin::Notifications,
                enabled: false,
            })
            .await;
        assert!(matches!(harness.next().await, KdeConnectEvent::Changed(_)));
        assert_eq!(
            harness.next().await,
            KdeConnectEvent::OperationFailed("Pixel: refused".to_string())
        );
    }
}
