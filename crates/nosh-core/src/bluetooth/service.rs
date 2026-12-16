//! The Bluetooth service.
//!
//! Power saving rules:
//!
//! - No polling, also not for a BlueZ that is not running.
//! - Signal bursts are collapsed into one read.
//! - The radio searches only after an explicit `Scan`, for a limited time, and
//!   stops as soon as the dropdown closes or a device is chosen.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_channel::{Receiver, Sender};
use tokio::sync::oneshot;
use tokio::task::{JoinError, JoinSet};
use tokio::time::Instant;

use crate::backoff::{Backoff, RetryPolicy};
use crate::bluetooth::backend::{AgentRequest, BluetoothBackendEvent, BluetoothBackendRef};
use crate::bluetooth::bluez::BluezBackend;
use crate::bluetooth::model::{
    BluetoothCommand, BluetoothEvent, BluetoothModel, DeviceActivity, PairingPrompt,
};
use crate::error::BackendError;
use crate::event::Emitter;
use crate::service::{seed, stop_task, wait_or_closed};

#[derive(Debug, Clone)]
pub struct BluetoothServiceConfig {
    pub retry: RetryPolicy,
    /// A connection that lasted this long resets the backoff.
    pub stable_connection: Duration,
    /// Signal bursts inside this window collapse into one read.
    pub debounce: Duration,
    pub scan_duration: Duration,
}

impl Default for BluetoothServiceConfig {
    fn default() -> Self {
        Self {
            retry: RetryPolicy::default(),
            stable_connection: Duration::from_secs(5),
            debounce: Duration::from_millis(250),
            scan_duration: Duration::from_secs(30),
        }
    }
}

pub struct BluetoothService {
    backend: BluetoothBackendRef,
    config: BluetoothServiceConfig,
}

impl BluetoothService {
    pub fn from_env_with(config: BluetoothServiceConfig) -> Self {
        Self::with_backend(Arc::new(BluezBackend::new()), config)
    }

    pub fn with_backend(backend: BluetoothBackendRef, config: BluetoothServiceConfig) -> Self {
        Self { backend, config }
    }

    /// Runs until the command receiver closes or the event receiver is dropped.
    pub async fn run(
        self,
        commands: Receiver<BluetoothCommand>,
        events: impl Into<Emitter<BluetoothEvent>>,
    ) {
        let events = events.into();
        let mut backoff = Backoff::new(self.config.retry, seed());

        loop {
            match self.wait_available(&commands).await {
                Ok(true) => {}
                Ok(false) => return,
                Err(error) => {
                    tracing::debug!(%error, "waiting for BlueZ failed");
                    if wait_or_closed(&commands, backoff.next_delay()).await {
                        return;
                    }
                    continue;
                }
            }

            let connected_at = Instant::now();
            if self.run_session(&commands, &events).await == Stop::Closed
                || events.send(BluetoothEvent::Unavailable).await.is_err()
            {
                return;
            }

            if connected_at.elapsed() >= self.config.stable_connection {
                backoff.reset();
            }
            if wait_or_closed(&commands, backoff.next_delay()).await {
                return;
            }
        }
    }

    /// Returns false when the shell is shutting down.
    async fn wait_available(
        &self,
        commands: &Receiver<BluetoothCommand>,
    ) -> Result<bool, BackendError> {
        let available = self.backend.wait_available();
        tokio::pin!(available);
        loop {
            tokio::select! {
                result = &mut available => return result.map(|()| true),
                command = commands.recv() => {
                    if command.is_err() {
                        return Ok(false);
                    }
                }
            }
        }
    }

    async fn run_session(
        &self,
        commands: &Receiver<BluetoothCommand>,
        events: &Emitter<BluetoothEvent>,
    ) -> Stop {
        let (watch_tx, watch_rx) = async_channel::bounded(8);
        let backend = Arc::clone(&self.backend);
        let mut watch = tokio::spawn(async move { backend.watch(watch_tx).await });
        let (agent_tx, agent_rx) = async_channel::bounded(1);
        let mut session = Session {
            backend: &self.backend,
            config: &self.config,
            events,
            state: None,
            details: false,
            refresh_at: None,
            scan_until: None,
            busy: HashMap::new(),
            operations: JoinSet::new(),
            agent: agent_tx,
            prompt: None,
        };

        let stop = loop {
            let result = tokio::select! {
                command = commands.recv() => match command {
                    Ok(command) => session.command(command).await,
                    Err(_) => Err(Stop::Closed),
                },
                event = watch_rx.recv() => match event {
                    Ok(BluetoothBackendEvent::Ready) => session.refresh().await,
                    Ok(BluetoothBackendEvent::Changed) => {
                        session.refresh_soon();
                        Ok(())
                    }
                    Err(_) => Err(Stop::Lost),
                },
                Some(result) = session.operations.join_next() => {
                    session.operation_finished(result).await
                }
                Ok(request) = agent_rx.recv() => session.prompt(request).await,
                () = sleep_until(session.refresh_at) => session.refresh().await,
                () = sleep_until(session.scan_until) => {
                    session.stop_scan().await;
                    session.emit_changed().await
                }
            };
            if let Err(stop) = result {
                break stop;
            }
        };

        if stop == Stop::Lost {
            session.stop_scan().await;
        }
        if watch.is_finished() {
            if let Ok(Err(error)) = (&mut watch).await {
                tracing::warn!(%error, "the Bluetooth watch ended");
            }
        } else {
            stop_task(&mut watch).await;
        }
        stop
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Why a connected session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// The UI is gone: stop for good.
    Closed,
    /// BlueZ is gone or unreadable: report and reconnect.
    Lost,
}

struct Finished {
    device: String,
    activity: DeviceActivity,
    result: Result<(), BackendError>,
}

/// The state of one connection to the backend.
struct Session<'a> {
    backend: &'a BluetoothBackendRef,
    config: &'a BluetoothServiceConfig,
    events: &'a Emitter<BluetoothEvent>,
    /// `None` until the first read.
    state: Option<BluetoothModel>,
    /// Whether the model carries nearby devices.
    details: bool,
    refresh_at: Option<Instant>,
    scan_until: Option<Instant>,
    /// Connecting and pairing take many seconds, so they run as tasks and the
    /// user can still cancel them.
    busy: HashMap<String, DeviceActivity>,
    operations: JoinSet<Finished>,
    agent: Sender<AgentRequest>,
    prompt: Option<OpenPrompt>,
}

struct OpenPrompt {
    prompt: PairingPrompt,
    answer: Option<oneshot::Sender<String>>,
}

impl Session<'_> {
    async fn emit(&self, event: BluetoothEvent) -> Result<(), Stop> {
        self.events.send(event).await.map_err(|_| Stop::Closed)
    }

    /// Adds what the shell itself is doing to a model read from the backend.
    fn decorate(&self, model: &mut BluetoothModel) {
        model.scanning = self.scan_until.is_some();
        for device in &mut model.devices {
            device.activity = self.busy.get(&device.id).copied();
        }
    }

    /// Sends the state even when it is the same, for a switch that moved ahead
    /// of the backend.
    async fn emit_changed(&mut self) -> Result<(), Stop> {
        let Some(mut state) = self.state.take() else {
            return Ok(());
        };
        self.decorate(&mut state);
        self.state = Some(state.clone());
        self.emit(BluetoothEvent::Changed(state)).await
    }

    async fn fail(&self, device: Option<&str>, error: BackendError) -> Result<(), Stop> {
        let name = device
            .and_then(|id| self.state.as_ref()?.device(id))
            .map(|device| device.name.as_str());
        let message = match name {
            Some(name) => format!("{name}: {error}"),
            None => error.to_string(),
        };
        tracing::warn!(error = %message, "a Bluetooth action failed");
        self.emit(BluetoothEvent::OperationFailed(message)).await
    }

    fn refresh_soon(&mut self) {
        self.refresh_at
            .get_or_insert_with(|| Instant::now() + self.config.debounce);
    }

    async fn refresh(&mut self) -> Result<(), Stop> {
        self.refresh_at = None;
        let mut model = match self.backend.read(self.details).await {
            Ok(model) => model,
            Err(error) => {
                tracing::warn!(%error, "a Bluetooth read failed");
                return Err(Stop::Lost);
            }
        };
        if !model.powered {
            // BlueZ ends the search itself when the adapter goes off.
            self.scan_until = None;
        }
        self.decorate(&mut model);
        let event = match &self.state {
            None => BluetoothEvent::Snapshot(model.clone()),
            Some(state) if *state != model => BluetoothEvent::Changed(model.clone()),
            Some(_) => return Ok(()),
        };
        self.state = Some(model);
        self.emit(event).await
    }

    async fn command(&mut self, command: BluetoothCommand) -> Result<(), Stop> {
        match command {
            BluetoothCommand::SetPowered(powered) => {
                if let Err(error) = self.backend.set_powered(powered).await {
                    self.fail(None, error).await?;
                    self.emit_changed().await?;
                }
                Ok(())
            }
            BluetoothCommand::SetDetails(details) => self.set_details(details).await,
            BluetoothCommand::Scan => self.scan().await,
            BluetoothCommand::Connect(device) => {
                self.start(device, DeviceActivity::Connecting).await
            }
            BluetoothCommand::Disconnect(device) => {
                self.start(device, DeviceActivity::Disconnecting).await
            }
            BluetoothCommand::Pair(device) => self.start(device, DeviceActivity::Pairing).await,
            BluetoothCommand::AnswerPairing(code) => {
                let answer = self.prompt.take().and_then(|prompt| prompt.answer);
                if let Some(answer) = answer {
                    let _ = answer.send(code);
                }
                Ok(())
            }
            BluetoothCommand::CancelPairing(device) => self.cancel_pairing(device).await,
            BluetoothCommand::Forget(device) => {
                if let Err(error) = self.backend.forget(&device).await {
                    self.fail(Some(&device), error).await?;
                }
                Ok(())
            }
        }
    }

    async fn set_details(&mut self, details: bool) -> Result<(), Stop> {
        self.details = details;
        if !details {
            self.stop_scan().await;
            if let Some(open) = &self.prompt {
                let device = open.prompt.device.clone();
                self.cancel_pairing(device).await?;
            }
        }
        self.refresh().await
    }

    async fn scan(&mut self) -> Result<(), Stop> {
        if self.scan_until.is_none() {
            if let Err(error) = self.backend.set_scanning(true).await {
                return self.fail(None, error).await;
            }
        }
        self.details = true;
        self.scan_until = Some(Instant::now() + self.config.scan_duration);
        self.emit_changed().await?;
        self.refresh().await
    }

    async fn stop_scan(&mut self) {
        if self.scan_until.take().is_none() {
            return;
        }
        if let Err(error) = self.backend.set_scanning(false).await {
            tracing::debug!(%error, "stopping a Bluetooth scan failed");
        }
    }

    async fn start(&mut self, device: String, activity: DeviceActivity) -> Result<(), Stop> {
        let allowed = match self.busy.get(&device) {
            None => true,
            // Disconnecting is how BlueZ cancels a connection attempt.
            Some(current) => {
                *current == DeviceActivity::Connecting && activity == DeviceActivity::Disconnecting
            }
        };
        if !allowed {
            return Ok(());
        }
        if activity == DeviceActivity::Pairing && self.is_pairing() {
            let error = BackendError::Message("Another device is still pairing".to_string());
            return self.fail(Some(&device), error).await;
        }
        // Searching slows the connection down and the device is already found.
        self.stop_scan().await;

        self.busy.insert(device.clone(), activity);
        let backend = Arc::clone(self.backend);
        let agent = self.agent.clone();
        self.operations.spawn(async move {
            let result = match activity {
                DeviceActivity::Connecting => backend.connect(&device).await,
                DeviceActivity::Disconnecting => backend.disconnect(&device).await,
                DeviceActivity::Pairing => backend.pair(&device, agent).await,
                DeviceActivity::Cancelling => Ok(()),
            };
            Finished {
                device,
                activity,
                result,
            }
        });
        self.emit_changed().await
    }

    fn is_pairing(&self) -> bool {
        self.busy.values().any(|activity| {
            matches!(
                activity,
                DeviceActivity::Pairing | DeviceActivity::Cancelling
            )
        })
    }

    async fn operation_finished(
        &mut self,
        result: Result<Finished, JoinError>,
    ) -> Result<(), Stop> {
        let finished = match result {
            Ok(finished) => finished,
            Err(error) => {
                tracing::error!(%error, "a Bluetooth task panicked");
                return Err(Stop::Lost);
            }
        };
        let current = self.busy.get(&finished.device).copied();
        let cancelled = current == Some(DeviceActivity::Cancelling);
        if finished.activity == DeviceActivity::Pairing {
            self.prompt = None;
        } else if current != Some(finished.activity) {
            // A connection attempt that a disconnect has replaced.
            return Ok(());
        }
        self.busy.remove(&finished.device);
        if let Err(error) = finished.result {
            if !cancelled {
                self.fail(Some(&finished.device), error).await?;
            }
        }
        self.emit_changed().await?;
        self.refresh().await
    }

    async fn prompt(&mut self, request: AgentRequest) -> Result<(), Stop> {
        let AgentRequest { prompt, answer } = request;
        if self.busy.get(&prompt.device) != Some(&DeviceActivity::Pairing) {
            return Ok(());
        }
        if !self.details {
            // Nobody can see the question. Dropping the answer refuses it.
            return self.cancel_pairing(prompt.device).await;
        }
        let repeated = self
            .prompt
            .as_ref()
            .is_some_and(|open| open.prompt == prompt);
        self.prompt = Some(OpenPrompt {
            prompt: prompt.clone(),
            answer,
        });
        if repeated {
            return Ok(());
        }
        self.emit(BluetoothEvent::PairingRequested(prompt)).await
    }

    async fn cancel_pairing(&mut self, device: String) -> Result<(), Stop> {
        if self.busy.get(&device) != Some(&DeviceActivity::Pairing) {
            return Ok(());
        }
        self.prompt = None;
        if let Err(error) = self.backend.cancel_pairing(&device).await {
            tracing::debug!(%error, "cancelling a pairing failed");
        }
        self.busy.insert(device, DeviceActivity::Cancelling);
        self.emit_changed().await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use tokio::sync::Notify;

    use super::*;
    use crate::bluetooth::backend::BluetoothBackend;
    use crate::bluetooth::model::{BluetoothDevice, PairingRequest};
    use crate::event::Event;

    const DEVICE: &str = "/org/bluez/hci0/dev_1";

    #[derive(Default)]
    struct FakeBackend {
        model: Mutex<BluetoothModel>,
        calls: Mutex<Vec<String>>,
        events: Mutex<Option<Sender<BluetoothBackendEvent>>>,
        /// Ends a running connect or pair with an error.
        abort: Notify,
        refuse_power: bool,
    }

    impl FakeBackend {
        fn record(&self, call: impl Into<String>) {
            self.calls.lock().unwrap().push(call.into());
        }

        fn count(&self, call: &str) -> usize {
            let calls = self.calls.lock().unwrap();
            calls.iter().filter(|name| *name == call).count()
        }

        async fn changed(&self) {
            let events = self.events.lock().unwrap().clone().unwrap();
            events.send(BluetoothBackendEvent::Changed).await.unwrap();
        }
    }

    fn refused() -> BackendError {
        BackendError::Message("refused".to_string())
    }

    #[async_trait]
    impl BluetoothBackend for FakeBackend {
        fn name(&self) -> &'static str {
            "fake"
        }

        async fn wait_available(&self) -> Result<(), BackendError> {
            Ok(())
        }

        async fn read(&self, nearby: bool) -> Result<BluetoothModel, BackendError> {
            self.record("read");
            let mut model = self.model.lock().unwrap().clone();
            model.devices.retain(|device| nearby || device.is_known());
            Ok(model)
        }

        async fn set_powered(&self, _powered: bool) -> Result<(), BackendError> {
            if self.refuse_power {
                return Err(refused());
            }
            Ok(())
        }

        async fn set_scanning(&self, scanning: bool) -> Result<(), BackendError> {
            self.record(if scanning { "scan" } else { "stop scan" });
            Ok(())
        }

        async fn connect(&self, _device: &str) -> Result<(), BackendError> {
            self.record("connect");
            self.abort.notified().await;
            Err(refused())
        }

        async fn disconnect(&self, _device: &str) -> Result<(), BackendError> {
            self.record("disconnect");
            self.abort.notify_one();
            Ok(())
        }

        async fn pair(
            &self,
            device: &str,
            requests: Sender<AgentRequest>,
        ) -> Result<(), BackendError> {
            let (answer, answered) = oneshot::channel();
            let prompt = PairingPrompt {
                device: device.to_string(),
                request: PairingRequest::Enter,
            };
            let answer = Some(answer);
            let _ = requests.send(AgentRequest { prompt, answer }).await;
            let code = answered.await.map_err(|_| refused())?;
            self.record(format!("paired with {code}"));
            Ok(())
        }

        async fn cancel_pairing(&self, _device: &str) -> Result<(), BackendError> {
            self.record("cancel pairing");
            Ok(())
        }

        async fn forget(&self, _device: &str) -> Result<(), BackendError> {
            Ok(())
        }

        async fn watch(&self, events: Sender<BluetoothBackendEvent>) -> Result<(), BackendError> {
            *self.events.lock().unwrap() = Some(events.clone());
            let _ = events.send(BluetoothBackendEvent::Ready).await;
            std::future::pending().await
        }
    }

    struct Harness {
        backend: Arc<FakeBackend>,
        commands: Sender<BluetoothCommand>,
        events: Receiver<Event>,
    }

    impl Harness {
        /// Starts with one device that is in range but not paired.
        async fn start(backend: FakeBackend) -> Self {
            *backend.model.lock().unwrap() = BluetoothModel {
                available: true,
                powered: true,
                scanning: false,
                devices: vec![BluetoothDevice {
                    id: DEVICE.to_string(),
                    name: "Keyboard".to_string(),
                    ..BluetoothDevice::default()
                }],
            };
            let backend = Arc::new(backend);
            let service = BluetoothService::with_backend(
                Arc::clone(&backend) as BluetoothBackendRef,
                BluetoothServiceConfig::default(),
            );
            let (commands, command_rx) = async_channel::unbounded();
            let (event_tx, events) = async_channel::unbounded();
            tokio::spawn(service.run(command_rx, event_tx));
            let harness = Self {
                backend,
                commands,
                events,
            };
            assert!(matches!(harness.next().await, BluetoothEvent::Snapshot(_)));
            harness
        }

        async fn send(&self, command: BluetoothCommand) {
            self.commands.send(command).await.unwrap();
        }

        async fn next(&self) -> BluetoothEvent {
            match self.events.recv().await.unwrap() {
                Event::Bluetooth(event) => event,
                other => panic!("unexpected event: {other:?}"),
            }
        }

        async fn until(&self, done: impl Fn(&BluetoothModel) -> bool) {
            loop {
                if let BluetoothEvent::Changed(model) = self.next().await {
                    if done(&model) {
                        return;
                    }
                }
            }
        }

        async fn until_activity(&self, activity: Option<DeviceActivity>) {
            self.until(|model| {
                model
                    .device(DEVICE)
                    .is_some_and(|device| device.activity == activity)
            })
            .await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_scan_ends_by_itself() {
        let harness = Harness::start(FakeBackend::default()).await;
        harness.send(BluetoothCommand::Scan).await;
        harness
            .until(|model| model.scanning && model.devices.len() == 1)
            .await;

        let started = Instant::now();
        harness.until(|model| !model.scanning).await;
        assert!(started.elapsed() <= BluetoothServiceConfig::default().scan_duration);
        assert_eq!(harness.backend.count("stop scan"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn closing_the_dropdown_ends_the_scan_and_hides_strangers() {
        let harness = Harness::start(FakeBackend::default()).await;
        harness.send(BluetoothCommand::Scan).await;
        harness.until(|model| !model.devices.is_empty()).await;
        harness.send(BluetoothCommand::SetDetails(false)).await;
        harness
            .until(|model| !model.scanning && model.devices.is_empty())
            .await;
        assert_eq!(harness.backend.count("stop scan"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_signal_burst_costs_one_read() {
        let harness = Harness::start(FakeBackend::default()).await;
        for _ in 0..5 {
            harness.backend.changed().await;
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(harness.backend.count("read"), 2);
        assert!(harness.events.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_attempt_can_be_cancelled() {
        let harness = Harness::start(FakeBackend::default()).await;
        harness.send(BluetoothCommand::Scan).await;
        harness
            .send(BluetoothCommand::Connect(DEVICE.to_string()))
            .await;
        harness
            .until_activity(Some(DeviceActivity::Connecting))
            .await;
        assert_eq!(harness.backend.count("stop scan"), 1);

        harness
            .send(BluetoothCommand::Disconnect(DEVICE.to_string()))
            .await;
        harness.until_activity(None).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(harness.events.is_empty(), "a cancelled attempt is no error");
    }

    #[tokio::test(start_paused = true)]
    async fn the_entered_code_reaches_the_device() {
        let harness = Harness::start(FakeBackend::default()).await;
        harness.send(BluetoothCommand::SetDetails(true)).await;
        harness
            .send(BluetoothCommand::Pair(DEVICE.to_string()))
            .await;
        while !matches!(harness.next().await, BluetoothEvent::PairingRequested(_)) {}
        harness
            .send(BluetoothCommand::AnswerPairing("1234".to_string()))
            .await;
        harness.until_activity(None).await;
        assert_eq!(harness.backend.count("paired with 1234"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_prompt_nobody_sees_cancels_the_pairing() {
        let harness = Harness::start(FakeBackend::default()).await;
        harness
            .send(BluetoothCommand::Pair(DEVICE.to_string()))
            .await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(harness.backend.count("cancel pairing"), 1);
        while let Ok(Event::Bluetooth(event)) = harness.events.try_recv() {
            assert!(matches!(event, BluetoothEvent::Changed(_)), "{event:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_power_switch_reports_the_unchanged_state() {
        let harness = Harness::start(FakeBackend {
            refuse_power: true,
            ..FakeBackend::default()
        })
        .await;
        harness.send(BluetoothCommand::SetPowered(false)).await;
        assert_eq!(
            harness.next().await,
            BluetoothEvent::OperationFailed("refused".to_string())
        );
        harness.until(|model| model.powered).await;
    }
}
