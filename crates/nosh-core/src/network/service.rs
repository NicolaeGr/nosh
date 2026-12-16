//! The network service.
//!
//! NetworkManager is optional at build time and required for any network
//! control. A missing service reports the feature as unavailable and retries
//! with backoff, so the rest of quick settings keeps working.
//!
//! Power saving rules:
//!
//! - No polling. State arrives from D-Bus signals.
//! - Signal bursts are debounced into one read.
//! - The access point list is part of the model only while the network
//!   dropdown is open. `WifiSetDetails(false)` drops it again.
//! - `RequestScan` runs only on an explicit `WifiScan`, sent by the dropdown
//!   open handler and the refresh button.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_channel::Receiver;

use crate::backoff::{Backoff, RetryPolicy};
use crate::event::Emitter;
use crate::network::backend::{NetworkBackendEvent, NetworkBackendRef};
use crate::network::model::{ssid_to_utf8, NetworkModel};
use crate::network::nm::NetworkManagerBackend;
use crate::network::NetworkCommand;
use crate::network::NetworkEvent;
use crate::service::{seed, stop_task, wait_or_closed};

#[derive(Debug, Clone)]
pub struct NetworkServiceConfig {
    pub retry: RetryPolicy,
    /// A connection that lasted this long resets the backoff.
    pub stable_connection: Duration,
    /// Signal bursts inside this window collapse into one read.
    pub debounce: Duration,
    /// How long the scanning flag stays set when NetworkManager sends no
    /// completion signal.
    pub scan_timeout: Duration,
}

impl Default for NetworkServiceConfig {
    fn default() -> Self {
        Self {
            retry: RetryPolicy::default(),
            stable_connection: Duration::from_secs(5),
            debounce: Duration::from_millis(300),
            scan_timeout: Duration::from_secs(15),
        }
    }
}

pub struct NetworkService {
    backend: NetworkBackendRef,
    config: NetworkServiceConfig,
}

impl NetworkService {
    pub fn from_env() -> Self {
        Self::from_env_with(NetworkServiceConfig::default())
    }

    pub fn from_env_with(config: NetworkServiceConfig) -> Self {
        Self::with_backend(Arc::new(NetworkManagerBackend::new()), config)
    }

    pub fn with_backend(backend: NetworkBackendRef, config: NetworkServiceConfig) -> Self {
        Self { backend, config }
    }

    /// Runs until the command receiver closes or the event receiver is dropped.
    pub async fn run(
        self,
        commands: Receiver<NetworkCommand>,
        events: impl Into<Emitter<NetworkEvent>>,
    ) {
        let events = events.into();
        let mut backoff = Backoff::new(self.config.retry, seed());
        let (scan_done, scan_results) = async_channel::unbounded::<u64>();
        let mut scan = 0u64;

        loop {
            if commands.is_closed() || events.is_closed() {
                return;
            }

            if let Err(error) = self.backend.probe().await {
                tracing::debug!(
                    backend = self.backend.name(),
                    %error,
                    "NetworkManager is not available"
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

            tracing::info!(
                feature = "network",
                backend = self.backend.name(),
                "selected network backend"
            );

            // The overview always loads. Access points wait for the dropdown.
            let state = match self.backend.read(false).await {
                Ok(model) => model,
                Err(error) => {
                    tracing::warn!(
                        backend = self.backend.name(),
                        %error,
                        "the initial network read failed"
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
            };
            if emit_snapshot(&events, &state).await.is_err() {
                return;
            }

            let mut session = Session {
                backend: &self.backend,
                config: &self.config,
                events: &events,
                state,
                details: false,
                scanning: false,
                scan,
                scan_done: scan_done.clone(),
            };

            let (watch_tx, watch_rx) = async_channel::bounded(8);
            let backend = Arc::clone(&self.backend);
            let mut watch = tokio::spawn(async move { backend.watch(watch_tx).await });
            let connected_at = Instant::now();

            let stop = loop {
                let result = tokio::select! {
                    result = commands.recv() => match result {
                        Ok(command) => session.command(command).await,
                        Err(_) => Err(Stop::Closed),
                    },
                    event = watch_rx.recv() => match event {
                        Ok(event) => session.backend_event(event, &watch_rx).await,
                        Err(_) => Err(Stop::Lost),
                    },
                    done = scan_results.recv() => match done {
                        Ok(done) => session.scan_timed_out(done).await,
                        Err(_) => Err(Stop::Lost),
                    },
                    result = &mut watch => {
                        log_watch_end(self.backend.name(), result);
                        Err(Stop::Lost)
                    }
                };
                if let Err(stop) = result {
                    break stop;
                }
            };
            scan = session.scan;

            stop_task(&mut watch).await;
            if stop == Stop::Closed || report_unavailable(&events).await.is_err() {
                return;
            }

            if connected_at.elapsed() >= self.config.stable_connection {
                backoff.reset();
            }
            let delay = backoff.next_delay();
            tracing::debug!(?delay, "reconnecting the network backend");
            if wait_or_closed(&commands, delay).await {
                return;
            }
        }
    }
}

/// Why a connected session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// The UI is gone: stop for good.
    Closed,
    /// NetworkManager is gone or unreadable: report and reconnect.
    Lost,
}

/// The state of one connection to the backend.
struct Session<'a> {
    backend: &'a NetworkBackendRef,
    config: &'a NetworkServiceConfig,
    events: &'a Emitter<NetworkEvent>,
    state: NetworkModel,
    /// Whether the model carries the access point list.
    details: bool,
    scanning: bool,
    /// The generation of the running scan. A timeout for an older one is
    /// ignored.
    scan: u64,
    scan_done: async_channel::Sender<u64>,
}

impl Session<'_> {
    async fn emit(&self, event: NetworkEvent) -> Result<(), Stop> {
        self.events.send(event).await.map_err(|_| Stop::Closed)
    }

    async fn emit_changed(&self) -> Result<(), Stop> {
        self.emit(NetworkEvent::Changed(self.state.clone())).await
    }

    async fn fail(&self, message: String) -> Result<(), Stop> {
        self.emit(NetworkEvent::OperationFailed(message)).await
    }

    /// Read the state again. `always` emits it even when nothing changed, for
    /// a control the UI moved ahead of the backend.
    async fn refresh(&mut self, always: bool) -> Result<(), Stop> {
        match self.backend.read(self.details).await {
            Ok(mut model) => {
                model.wifi.scanning = self.scanning;
                if always || model != self.state {
                    self.state = model;
                    self.emit_changed().await?;
                }
                Ok(())
            }
            Err(error) => {
                tracing::warn!(%error, "a network read failed");
                Ok(())
            }
        }
    }

    async fn command(&mut self, command: NetworkCommand) -> Result<(), Stop> {
        match command {
            NetworkCommand::WifiSetDetails(value) => {
                if value == self.details {
                    return Ok(());
                }
                self.details = value;
                self.scanning = false;
                self.refresh(true).await?;
            }
            NetworkCommand::WifiSetEnabled(enabled) => {
                if let Err(error) = self.backend.set_wifi_enabled(enabled).await {
                    tracing::warn!(%error, "setting Wi-Fi power failed");
                    self.fail(error.to_string()).await?;
                    // The switch moved on the click. Nothing else changed, so
                    // no signal would move it back.
                    self.refresh(true).await?;
                }
            }
            NetworkCommand::WifiScan => self.scan().await?,
            NetworkCommand::WifiActivate { ssid, password } => {
                if let Err(error) = self
                    .backend
                    .activate_wifi(&ssid, password.as_deref(), None)
                    .await
                {
                    let ssid = ssid_to_utf8(&ssid);
                    tracing::warn!(%error, %ssid, "connecting to Wi-Fi failed");
                    self.fail(error.to_string()).await?;
                }
                // The connect result arrives through the watch.
            }
            NetworkCommand::WifiDeactivate => {
                if let Err(error) = self.backend.deactivate_wifi().await {
                    tracing::warn!(%error, "disconnecting Wi-Fi failed");
                    self.fail(error.to_string()).await?;
                }
            }
            NetworkCommand::WifiForget(ssid) => {
                if let Err(error) = self.backend.forget_wifi(&ssid).await {
                    let ssid = ssid_to_utf8(&ssid);
                    tracing::warn!(%error, %ssid, "forgetting a Wi-Fi network failed");
                    self.fail(error.to_string()).await?;
                }
                self.refresh(false).await?;
            }
            NetworkCommand::WiredSetEnabled { interface, enabled } => {
                if let Err(error) = self.backend.set_wired_enabled(&interface, enabled).await {
                    tracing::warn!(%error, %interface, "setting a wired interface failed");
                    self.fail(error.to_string()).await?;
                }
                // The disable flag is backend state, so refresh now.
                self.refresh(true).await?;
            }
            NetworkCommand::VpnActivate(uuid) => {
                if let Err(error) = self.backend.activate_vpn(&uuid).await {
                    tracing::warn!(%error, %uuid, "activating a VPN failed");
                    self.fail(error.to_string()).await?;
                }
            }
            NetworkCommand::VpnDeactivate(uuid) => {
                if let Err(error) = self.backend.deactivate_vpn(&uuid).await {
                    tracing::warn!(%error, %uuid, "deactivating a VPN failed");
                    self.fail(error.to_string()).await?;
                }
            }
            NetworkCommand::AirplaneModeSet(enabled) => {
                if let Err(error) = self.backend.set_airplane_mode(enabled).await {
                    tracing::warn!(%error, "setting airplane mode failed");
                    self.fail(error.to_string()).await?;
                }
                self.refresh(true).await?;
            }
            NetworkCommand::Refresh => self.refresh(false).await?,
        }
        Ok(())
    }

    async fn scan(&mut self) -> Result<(), Stop> {
        let loaded = self.details;
        self.details = true;
        self.scan = self.scan.wrapping_add(1);
        let result = self.backend.scan_wifi().await;
        if !loaded {
            // Show the access points NetworkManager already knows while the
            // new scan runs.
            match self.backend.read(true).await {
                Ok(model) => self.state = model,
                Err(error) => tracing::warn!(%error, "a network read before a scan failed"),
            }
        }
        match result {
            Ok(()) => {
                self.scanning = true;
                self.state.wifi.scanning = true;
                self.emit(NetworkEvent::ScanStarted).await?;
                self.emit_changed().await?;
                // NetworkManager reports the end through LastScan. The timer
                // covers a version that does not, and a scan that never ends.
                let timeout = self.config.scan_timeout;
                let done = self.scan_done.clone();
                let scan = self.scan;
                tokio::spawn(async move {
                    tokio::time::sleep(timeout).await;
                    let _ = done.send(scan).await;
                });
            }
            Err(error) => {
                tracing::debug!(%error, "requesting a Wi-Fi scan failed");
                self.scanning = false;
                self.state.wifi.scanning = false;
                if !loaded {
                    self.emit_changed().await?;
                }
                self.fail(error.to_string()).await?;
            }
        }
        Ok(())
    }

    async fn finish_scan(&mut self) -> Result<(), Stop> {
        self.scanning = false;
        // A late timer for this scan is now stale.
        self.scan = self.scan.wrapping_add(1);
        self.emit(NetworkEvent::ScanFinished).await?;
        self.refresh(true).await
    }

    async fn scan_timed_out(&mut self, scan: u64) -> Result<(), Stop> {
        if scan != self.scan || !self.scanning {
            return Ok(());
        }
        self.finish_scan().await
    }

    async fn backend_event(
        &mut self,
        event: NetworkBackendEvent,
        watch: &Receiver<NetworkBackendEvent>,
    ) -> Result<(), Stop> {
        let mut pending = vec![event];
        while let Some(event) = pending.pop() {
            match event {
                NetworkBackendEvent::Reconnected => match self.backend.read(self.details).await {
                    Ok(mut model) => {
                        model.wifi.scanning = self.scanning;
                        self.state = model;
                        self.emit(NetworkEvent::Snapshot(self.state.clone()))
                            .await?;
                    }
                    Err(error) => {
                        tracing::warn!(%error, "a network read after a reconnect failed");
                        return Err(Stop::Lost);
                    }
                },
                NetworkBackendEvent::ScanFinished if self.scanning => self.finish_scan().await?,
                NetworkBackendEvent::ActivationFailed(failure) => {
                    self.emit(NetworkEvent::ActivationFailed(failure)).await?;
                    // A VPN shows its failure in its row.
                    self.refresh(false).await?;
                }
                NetworkBackendEvent::Changed | NetworkBackendEvent::ScanFinished => {
                    // Collapse a burst of property changes into one read. Other
                    // events that arrive meanwhile are handled after it.
                    let Some(others) = debounce(watch, self.config.debounce).await else {
                        return Err(Stop::Lost);
                    };
                    match self.backend.read(self.details).await {
                        Ok(mut model) => {
                            model.wifi.scanning = self.scanning;
                            if model != self.state {
                                self.state = model;
                                self.emit_changed().await?;
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%error, "a network read after a change failed");
                            return Err(Stop::Lost);
                        }
                    }
                    pending.extend(others.into_iter().rev());
                }
            }
        }
        Ok(())
    }
}

/// Wait for the signal burst to settle. Returns the events that are not
/// plain changes, in order, or `None` when the watch closed.
async fn debounce(
    events: &Receiver<NetworkBackendEvent>,
    duration: Duration,
) -> Option<Vec<NetworkBackendEvent>> {
    let deadline = tokio::time::sleep(duration);
    tokio::pin!(deadline);
    let mut others = Vec::new();

    loop {
        tokio::select! {
            _ = &mut deadline => return Some(others),
            event = events.recv() => match event {
                Ok(NetworkBackendEvent::Changed) => continue,
                Ok(NetworkBackendEvent::Reconnected) => {
                    others.push(NetworkBackendEvent::Reconnected);
                    return Some(others);
                }
                Ok(event) => others.push(event),
                Err(_) => return None,
            },
        }
    }
}

fn log_watch_end(
    name: &str,
    result: Result<Result<(), crate::error::BackendError>, tokio::task::JoinError>,
) {
    match result {
        Ok(Ok(())) => tracing::debug!(backend = name, "the network watch ended"),
        Ok(Err(error)) => tracing::warn!(backend = name, %error, "the network watch failed"),
        Err(error) => tracing::warn!(backend = name, %error, "the network watch task panicked"),
    }
}

async fn emit_snapshot(events: &Emitter<NetworkEvent>, model: &NetworkModel) -> Result<(), ()> {
    events
        .send(NetworkEvent::Snapshot(model.clone()))
        .await
        .map_err(|_| ())
}

async fn report_unavailable(events: &Emitter<NetworkEvent>) -> Result<(), ()> {
    events.send(NetworkEvent::Unavailable).await.map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Event;
    use crate::network::backend::NetworkBackend;
    use crate::network::model::WifiModel;
    use async_channel::Sender;
    use async_trait::async_trait;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct FakeBackend {
        model: Mutex<NetworkModel>,
        events: Mutex<Option<Sender<NetworkBackendEvent>>>,
        scans: Mutex<u32>,
        airplane: Mutex<Vec<bool>>,
        details: Mutex<Vec<bool>>,
        wired: Mutex<Vec<(String, bool)>>,
        forgotten: Mutex<Vec<Vec<u8>>>,
        refuse_wifi_power: bool,
    }

    impl FakeBackend {
        async fn push(&self) {
            self.push_event(NetworkBackendEvent::Changed).await;
        }

        async fn push_event(&self, event: NetworkBackendEvent) {
            let events = self.events.lock().unwrap().clone();
            if let Some(events) = events {
                let _ = events.send(event).await;
            }
        }

        async fn watching(&self) {
            tokio::time::timeout(Duration::from_secs(1), async {
                while self.events.lock().unwrap().is_none() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
        }

        fn arc(self) -> Arc<Self> {
            Arc::new(self)
        }
    }

    #[async_trait]
    impl NetworkBackend for FakeBackend {
        fn name(&self) -> &'static str {
            "fake"
        }

        async fn probe(&self) -> Result<(), crate::error::BackendError> {
            Ok(())
        }

        async fn read(&self, details: bool) -> Result<NetworkModel, crate::error::BackendError> {
            self.details.lock().unwrap().push(details);
            let mut model = self.model.lock().unwrap().clone();
            if !details {
                model.wifi.access_points.clear();
            }
            Ok(model)
        }

        async fn set_wifi_enabled(&self, enabled: bool) -> Result<(), crate::error::BackendError> {
            if self.refuse_wifi_power {
                return Err(crate::error::BackendError::Message("refused".to_string()));
            }
            self.model.lock().unwrap().wifi.enabled = enabled;
            Ok(())
        }

        async fn scan_wifi(&self) -> Result<(), crate::error::BackendError> {
            *self.scans.lock().unwrap() += 1;
            Ok(())
        }

        async fn activate_wifi(
            &self,
            _ssid: &[u8],
            _password: Option<&str>,
            _security: Option<crate::network::model::SecurityType>,
        ) -> Result<(), crate::error::BackendError> {
            Ok(())
        }

        async fn deactivate_wifi(&self) -> Result<(), crate::error::BackendError> {
            Ok(())
        }

        async fn forget_wifi(&self, ssid: &[u8]) -> Result<(), crate::error::BackendError> {
            self.forgotten.lock().unwrap().push(ssid.to_vec());
            Ok(())
        }

        async fn set_wired_enabled(
            &self,
            interface: &str,
            enabled: bool,
        ) -> Result<(), crate::error::BackendError> {
            self.wired
                .lock()
                .unwrap()
                .push((interface.to_string(), enabled));
            Ok(())
        }

        async fn activate_vpn(&self, _uuid: &str) -> Result<(), crate::error::BackendError> {
            Ok(())
        }

        async fn deactivate_vpn(&self, _uuid: &str) -> Result<(), crate::error::BackendError> {
            Ok(())
        }

        async fn set_airplane_mode(&self, enabled: bool) -> Result<(), crate::error::BackendError> {
            self.airplane.lock().unwrap().push(enabled);
            self.model.lock().unwrap().airplane.enabled = enabled;
            Ok(())
        }

        async fn watch(
            &self,
            events: Sender<NetworkBackendEvent>,
        ) -> Result<(), crate::error::BackendError> {
            *self.events.lock().unwrap() = Some(events);
            std::future::pending().await
        }
    }

    fn model() -> NetworkModel {
        NetworkModel {
            available: true,
            wifi: WifiModel {
                available: true,
                enabled: true,
                state: crate::network::model::DeviceState::Activated,
                active_ssid: Some("home".to_string()),
                icon_name: "network-wireless-signal-good-symbolic".to_string(),
                access_points: vec![crate::network::model::AccessPointModel {
                    bssid: Some("aa:bb".to_string()),
                    strength: 70,
                    has_saved_profile: true,
                    active: true,
                    ..crate::network::model::AccessPointModel::new(
                        b"home",
                        crate::network::model::WifiMode::Infrastructure,
                        crate::network::model::SecurityType::Wpa2Psk,
                    )
                }],
                ..WifiModel::default()
            },
            ..NetworkModel::default()
        }
    }

    fn service(backend: Arc<FakeBackend>) -> NetworkService {
        NetworkService::with_backend(
            backend,
            NetworkServiceConfig {
                debounce: Duration::from_millis(10),
                scan_timeout: Duration::from_secs(30),
                ..NetworkServiceConfig::default()
            },
        )
    }

    fn start(
        service: NetworkService,
    ) -> (
        Sender<NetworkCommand>,
        Receiver<Event>,
        tokio::task::JoinHandle<()>,
    ) {
        let (commands, command_rx) = async_channel::unbounded();
        let (events, event_rx) = async_channel::unbounded();
        let handle = tokio::spawn(service.run(command_rx, events));
        (commands, event_rx, handle)
    }

    async fn next_network(events: &Receiver<Event>) -> NetworkEvent {
        loop {
            match events.recv().await.unwrap() {
                Event::Network(event) => return event,
                _ => continue,
            }
        }
    }

    #[tokio::test]
    async fn startup_reports_a_snapshot_without_access_points() {
        let backend = FakeBackend {
            model: Mutex::new(model()),
            ..FakeBackend::default()
        }
        .arc();
        let (_commands, events, handle) = start(service(Arc::clone(&backend)));

        match next_network(&events).await {
            NetworkEvent::Snapshot(model) => assert!(model.wifi.access_points.is_empty()),
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(backend.details.lock().unwrap().as_slice(), [false]);
        handle.abort();
    }

    #[tokio::test]
    async fn a_scan_loads_details_and_marks_scanning() {
        let backend = FakeBackend {
            model: Mutex::new(model()),
            ..FakeBackend::default()
        }
        .arc();
        let (commands, events, handle) = start(service(Arc::clone(&backend)));
        let _ = next_network(&events).await;

        commands.send(NetworkCommand::WifiScan).await.unwrap();

        assert!(matches!(
            next_network(&events).await,
            NetworkEvent::ScanStarted
        ));
        match next_network(&events).await {
            NetworkEvent::Changed(model) => {
                assert!(model.wifi.scanning);
                // The access points NetworkManager already knows show at once.
                assert_eq!(model.wifi.access_points.len(), 1);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(*backend.scans.lock().unwrap(), 1);
        assert_eq!(backend.details.lock().unwrap().as_slice(), [false, true]);
        handle.abort();
    }

    #[tokio::test]
    async fn last_scan_ends_the_scan_before_the_timeout() {
        let backend = FakeBackend {
            model: Mutex::new(model()),
            ..FakeBackend::default()
        }
        .arc();
        let (commands, events, handle) = start(service(Arc::clone(&backend)));
        let _ = next_network(&events).await;
        backend.watching().await;

        commands.send(NetworkCommand::WifiScan).await.unwrap();
        assert!(matches!(
            next_network(&events).await,
            NetworkEvent::ScanStarted
        ));
        let _ = next_network(&events).await;

        // The scan timeout is 30 s, so only LastScan can end it here.
        backend.push_event(NetworkBackendEvent::ScanFinished).await;
        let finished = tokio::time::timeout(Duration::from_secs(1), async {
            assert!(matches!(
                next_network(&events).await,
                NetworkEvent::ScanFinished
            ));
            next_network(&events).await
        })
        .await
        .unwrap();
        match finished {
            NetworkEvent::Changed(model) => {
                assert!(!model.wifi.scanning);
                assert_eq!(model.wifi.access_points.len(), 1);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        handle.abort();
    }

    #[tokio::test]
    async fn a_refused_wifi_switch_reports_the_unchanged_state() {
        let backend = FakeBackend {
            model: Mutex::new(model()),
            refuse_wifi_power: true,
            ..FakeBackend::default()
        }
        .arc();
        let (commands, events, handle) = start(service(Arc::clone(&backend)));
        let before = match next_network(&events).await {
            NetworkEvent::Snapshot(model) => model,
            other => panic!("unexpected event: {other:?}"),
        };

        commands
            .send(NetworkCommand::WifiSetEnabled(!before.wifi.enabled))
            .await
            .unwrap();
        assert!(matches!(
            next_network(&events).await,
            NetworkEvent::OperationFailed(_)
        ));
        match next_network(&events).await {
            NetworkEvent::Changed(model) => assert_eq!(model, before),
            other => panic!("unexpected event: {other:?}"),
        }
        handle.abort();
    }

    #[tokio::test]
    async fn a_failed_activation_reaches_the_ui_and_forget_reaches_the_backend() {
        let backend = FakeBackend {
            model: Mutex::new(model()),
            ..FakeBackend::default()
        }
        .arc();
        let (commands, events, handle) = start(service(Arc::clone(&backend)));
        let _ = next_network(&events).await;
        backend.watching().await;

        let failure = crate::network::model::ActivationFailure::wifi(b"home".to_vec(), 7);
        backend
            .push_event(NetworkBackendEvent::ActivationFailed(failure.clone()))
            .await;
        match next_network(&events).await {
            NetworkEvent::ActivationFailed(reported) => assert_eq!(reported, failure),
            other => panic!("unexpected event: {other:?}"),
        }

        commands
            .send(NetworkCommand::WifiForget(b"home".to_vec()))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while backend.forgotten.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            backend.forgotten.lock().unwrap().as_slice(),
            [b"home".to_vec()]
        );
        handle.abort();
    }

    #[tokio::test]
    async fn closing_the_dropdown_drops_the_access_point_list() {
        let backend = FakeBackend {
            model: Mutex::new(model()),
            ..FakeBackend::default()
        }
        .arc();
        let (commands, events, handle) = start(service(Arc::clone(&backend)));
        let _ = next_network(&events).await;

        commands.send(NetworkCommand::WifiScan).await.unwrap();
        let _ = next_network(&events).await;
        let _ = next_network(&events).await;

        commands
            .send(NetworkCommand::WifiSetDetails(false))
            .await
            .unwrap();
        match next_network(&events).await {
            NetworkEvent::Changed(model) => {
                assert!(model.wifi.access_points.is_empty());
                assert!(!model.wifi.scanning);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        handle.abort();
    }

    #[tokio::test]
    async fn airplane_mode_and_wired_commands_reach_the_backend() {
        let backend = FakeBackend {
            model: Mutex::new(model()),
            ..FakeBackend::default()
        }
        .arc();
        let (commands, events, handle) = start(service(Arc::clone(&backend)));
        let _ = next_network(&events).await;

        commands
            .send(NetworkCommand::AirplaneModeSet(true))
            .await
            .unwrap();
        match next_network(&events).await {
            NetworkEvent::Changed(model) => assert!(model.airplane.enabled),
            other => panic!("unexpected event: {other:?}"),
        }

        commands
            .send(NetworkCommand::WiredSetEnabled {
                interface: "eth0".to_string(),
                enabled: false,
            })
            .await
            .unwrap();
        let _ = next_network(&events).await;

        assert_eq!(*backend.airplane.lock().unwrap(), [true]);
        assert_eq!(
            backend.wired.lock().unwrap().as_slice(),
            [("eth0".to_string(), false)]
        );
        handle.abort();
    }

    #[tokio::test]
    async fn a_signal_burst_is_debounced_into_one_read() {
        let backend = FakeBackend {
            model: Mutex::new(model()),
            ..FakeBackend::default()
        }
        .arc();
        let (_commands, events, handle) = start(service(Arc::clone(&backend)));
        let _ = next_network(&events).await;

        // Wait for the watch to register its sender before emitting changes.
        backend.watching().await;

        let reads_before = backend.details.lock().unwrap().len();
        backend.push().await;
        backend.push().await;
        backend.push().await;

        // One read after the burst.
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if backend.details.lock().unwrap().len() > reads_before {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(backend.details.lock().unwrap().len(), reads_before + 1);
        handle.abort();
    }
}
