//! The brightness service.
//!
//! The service owns the device list, the last known values, and the command
//! queue. It never waits for a device: each write runs on its own task, one at
//! a time per device, and reports back to the actor. A newer value replaces the
//! one waiting behind a running write, so a slow DDC/CI call cannot hold up the
//! slider or another display. Slider movement is merged before it reaches a
//! backend.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_channel::{Receiver, Sender};
use tokio::time::Instant;

use crate::brightness::backend::{
    discover_first, resolve_device, BrightnessBackendRef, BrightnessCandidate,
};
use crate::brightness::brightnessctl::BrightnessctlBackend;
use crate::brightness::command::{CommandBackend, CommandDeviceConfig};
use crate::brightness::ddc::{DdcBackendBridge, DdcutilBackend, DEFAULT_DDC_TIMEOUT};
use crate::brightness::model::{
    clamp_percent, linear_raw_from_percent, raw_from_percent, BrightnessDevice, BrightnessDeviceId,
    BrightnessDeviceInfo, BrightnessKind, BrightnessReading, BrightnessSnapshotEntry,
    BrightnessSnapshotFile, DimReason, PERCENT_EPSILON,
};
use crate::brightness::snapshot;
use crate::brightness::sysfs::SysfsLogindBackend;
use crate::brightness::sysfs::{connected_outputs, DRM_ROOT};
use crate::brightness::BrightnessCommand;
use crate::brightness::BrightnessEvent;
use crate::error::BrightnessError;
use crate::event::Emitter;
use crate::origin::ChangeOrigin;
use crate::paths::NoshPaths;

#[derive(Debug, Clone)]
pub struct BrightnessServiceConfig {
    /// Merges slider movement into one backend write per device.
    pub debounce: Duration,
    /// The longest a queued value waits while new ones keep arriving, so a
    /// continuous slider drag still writes.
    pub debounce_max_wait: Duration,
    pub command_timeout: Duration,
    pub ddc_timeout: Duration,
    /// How often internal brightness files are checked for external changes.
    pub poll_interval: Duration,
    /// How often an unavailable DDC display is looked for again.
    pub ddc_retry_interval: Duration,
    /// Where the DRM connectors are listed. A change there starts a search for
    /// DDC displays.
    pub drm_root: PathBuf,
    pub keep_snapshot: bool,
    pub snapshot_path: Option<PathBuf>,
    pub command_devices: Vec<CommandDeviceConfig>,
}

impl Default for BrightnessServiceConfig {
    fn default() -> Self {
        Self {
            debounce: Duration::from_millis(50),
            debounce_max_wait: Duration::from_millis(100),
            command_timeout: Duration::from_secs(3),
            ddc_timeout: DEFAULT_DDC_TIMEOUT,
            poll_interval: Duration::from_secs(2),
            ddc_retry_interval: Duration::from_secs(30),
            drm_root: PathBuf::from(DRM_ROOT),
            keep_snapshot: false,
            snapshot_path: None,
            command_devices: Vec::new(),
        }
    }
}

pub struct BrightnessService {
    internal: Vec<BrightnessCandidate>,
    external: Vec<BrightnessCandidate>,
    command: Vec<BrightnessCandidate>,
    config: BrightnessServiceConfig,
}

impl BrightnessService {
    pub fn from_env() -> Self {
        Self::from_env_with(BrightnessServiceConfig::default())
    }

    pub fn from_env_with(mut config: BrightnessServiceConfig) -> Self {
        if config.snapshot_path.is_none() {
            if let Ok(paths) = NoshPaths::from_env() {
                config.snapshot_path = Some(paths.brightness_snapshot());
            }
        }

        let internal = vec![
            BrightnessCandidate::new("sysfs-logind", || {
                Ok(Arc::new(SysfsLogindBackend::new()) as BrightnessBackendRef)
            }),
            BrightnessCandidate::new("brightnessctl", || {
                Ok(Arc::new(BrightnessctlBackend::new()) as BrightnessBackendRef)
            }),
        ];

        let ddc_timeout = config.ddc_timeout;
        let external = vec![BrightnessCandidate::new("ddcutil", move || {
            let backend = DdcutilBackend::with_config("ddcutil", ddc_timeout);
            if !backend.available() {
                return Err(BrightnessError::Unavailable(
                    "ddcutil is not installed".to_string(),
                ));
            }
            Ok(Arc::new(DdcBackendBridge::new(Arc::new(backend))) as BrightnessBackendRef)
        })];

        let command = if config.command_devices.is_empty() {
            Vec::new()
        } else {
            let devices = config.command_devices.clone();
            let timeout = config.command_timeout;
            vec![BrightnessCandidate::new("command", move || {
                Ok(
                    Arc::new(CommandBackend::with_config(devices.clone(), "sh", timeout))
                        as BrightnessBackendRef,
                )
            })]
        };

        Self::with_candidates(internal, external, command, config)
    }

    pub fn with_candidates(
        internal: Vec<BrightnessCandidate>,
        external: Vec<BrightnessCandidate>,
        command: Vec<BrightnessCandidate>,
        config: BrightnessServiceConfig,
    ) -> Self {
        Self {
            internal,
            external,
            command,
            config,
        }
    }

    /// Runs until the command receiver closes or the event receiver is dropped.
    pub async fn run(
        self,
        commands: Receiver<BrightnessCommand>,
        events: impl Into<Emitter<BrightnessEvent>>,
    ) {
        let events = events.into();
        let (discovery_tx, discovery_rx) = async_channel::unbounded();
        let mut state = BrightnessState {
            debounce: Debounce::new(self.config.debounce, self.config.debounce_max_wait),
            ..BrightnessState::default()
        };
        let write_rx = state.write_rx.clone();
        let capture_rx = state.capture_rx.clone();

        self.discover_local(&mut state).await;
        if emit_snapshot(&events, &state).await.is_err() {
            return;
        }

        let mut outputs = connected_outputs(&self.config.drm_root).await;
        self.request_external_discovery(&mut state, &discovery_tx);

        let mut ticker = tokio::time::interval(self.config.poll_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut retry_ticker = tokio::time::interval(self.config.ddc_retry_interval);
        retry_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        retry_ticker.tick().await;

        loop {
            let debounce = async {
                match state.debounce.deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };

            tokio::select! {
                command = commands.recv() => {
                    let Ok(command) = command else {
                        return;
                    };
                    if self
                        .handle_command(command, &mut state, &events, &discovery_tx)
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                _ = debounce, if !state.queued.is_empty() => {
                    flush_queued(&mut state);
                }
                outcome = write_rx.recv() => {
                    let Ok(outcome) = outcome else {
                        return;
                    };
                    if finish_writes(&mut state, outcome, &events).await.is_err() {
                        return;
                    }
                }
                readings = capture_rx.recv() => {
                    let Ok(readings) = readings else {
                        return;
                    };
                    if self
                        .finish_capture(&mut state, readings, &events)
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                discovered = discovery_rx.recv() => {
                    let Ok(discovery) = discovered else {
                        return;
                    };
                    if apply_external(&mut state, discovery)
                        && emit_snapshot(&events, &state).await.is_err()
                    {
                        return;
                    }
                    state.discovering = false;
                    if std::mem::take(&mut state.discover_again) {
                        self.request_external_discovery(&mut state, &discovery_tx);
                    }
                }
                _ = ticker.tick() => {
                    if self.poll(&mut state, &events, false).await.is_err() {
                        return;
                    }
                    let current = connected_outputs(&self.config.drm_root).await;
                    if current != outputs {
                        outputs = current;
                        // A monitor may not answer DDC right after it is
                        // connected, so the retry ticker looks once more.
                        state.recheck = true;
                        self.request_external_discovery(&mut state, &discovery_tx);
                    }
                }
                _ = retry_ticker.tick() => {
                    // Hotplug is rare, so the full discovery runs on the slow
                    // ticker instead of on every poll.
                    if self.poll(&mut state, &events, true).await.is_err() {
                        return;
                    }
                    let retry = std::mem::take(&mut state.recheck) || state.devices.iter().any(|device| {
                        device.device.kind == BrightnessKind::ExternalDdc
                            && !device.device.available
                    });
                    if retry {
                        self.request_external_discovery(&mut state, &discovery_tx);
                    }
                }
            }
        }
    }

    async fn discover_local(&self, state: &mut BrightnessState) {
        if let Some(discovered) = discover_first(&self.internal).await {
            for info in discovered.devices.into_iter().take(1) {
                add_or_rebind(state, &self.internal, info).await;
            }
        }

        if let Some(discovered) = discover_first(&self.command).await {
            for info in discovered.devices {
                add_or_rebind(state, &self.command, info).await;
            }
        }
    }

    /// Starts a search for DDC displays. Only one runs at a time; a request
    /// made meanwhile runs after it.
    fn request_external_discovery(&self, state: &mut BrightnessState, sender: &Sender<Discovery>) {
        if self.external.is_empty() {
            return;
        }
        if state.discovering {
            state.discover_again = true;
            return;
        }
        state.discovering = true;
        let candidates = self.external.clone();
        let sender = sender.clone();
        tokio::spawn(async move {
            // DDC reads are slow. Bind every display here so the service only
            // has to insert the finished devices.
            let started = Instant::now();
            let mut bound = Vec::new();
            if let Some(discovered) = discover_first(&candidates).await {
                bound.reserve(discovered.devices.len());
                for info in discovered.devices {
                    if let Some(device) = bind_device(info, &candidates).await {
                        bound.push(device);
                    }
                }
            }
            let _ = sender
                .send(Discovery {
                    started,
                    devices: bound,
                })
                .await;
        });
    }

    async fn handle_command(
        &self,
        command: BrightnessCommand,
        state: &mut BrightnessState,
        events: &Emitter<BrightnessEvent>,
        discovery_tx: &Sender<Discovery>,
    ) -> Result<(), ()> {
        match command {
            BrightnessCommand::Set(percent) => {
                let targets = state
                    .devices
                    .iter()
                    .filter(|device| device.device.available)
                    .map(|device| (device.device.id.clone(), clamp_percent(percent)))
                    .collect();
                schedule(state, targets, events).await
            }
            BrightnessCommand::Step(delta) => {
                // A step becomes an absolute target before it enters the queue.
                // A queued value is the base so two rapid steps move twice.
                let targets = state
                    .devices
                    .iter()
                    .filter(|device| device.device.available)
                    .map(|device| {
                        let base = state
                            .pending_for(&device.device.id)
                            .unwrap_or(device.device.percent);
                        (device.device.id.clone(), clamp_percent(base + delta))
                    })
                    .collect();
                schedule(state, targets, events).await
            }
            BrightnessCommand::SetTarget { device, percent } => {
                if state.index(&device).is_none() {
                    tracing::warn!(device = %device, "unknown brightness target");
                    return Ok(());
                }
                schedule(state, vec![(device, clamp_percent(percent))], events).await
            }
            BrightnessCommand::Snapshot
            | BrightnessCommand::Dim { .. }
            | BrightnessCommand::Restore { .. } => {
                if state.capture.is_some() {
                    // These depend on the snapshot that is being taken.
                    state.backlog.push_back(command);
                    return Ok(());
                }
                self.handle_dim_command(command, state, events).await
            }
            BrightnessCommand::Rescan => {
                self.discover_local(state).await;
                self.request_external_discovery(state, discovery_tx);
                emit_snapshot(events, state).await
            }
        }
    }

    /// Runs a command that uses the saved levels. No capture may be running.
    async fn handle_dim_command(
        &self,
        command: BrightnessCommand,
        state: &mut BrightnessState,
        events: &Emitter<BrightnessEvent>,
    ) -> Result<(), ()> {
        match command {
            BrightnessCommand::Snapshot if !state.dim.is_empty() => {
                // A snapshot taken while dimmed would replace the saved levels
                // with the dimmed ones, so the restore would leave the screen
                // dim.
                tracing::debug!("ignoring a snapshot request while the screen is dimmed");
                Ok(())
            }
            BrightnessCommand::Snapshot => {
                flush_queued(state);
                start_capture(state, None);
                Ok(())
            }
            BrightnessCommand::Dim { value, reason } => {
                // A queued slider value goes to its write slot first, so the
                // dim level replaces it instead of being overtaken by it.
                flush_queued(state);
                dim(state, &self.config, reason, value).await;
                Ok(())
            }
            BrightnessCommand::Restore { reason } => {
                flush_queued(state);
                restore(state, &self.config, reason, events).await
            }
            other => {
                tracing::error!(?other, "not a dim command");
                Ok(())
            }
        }
    }

    /// Saves the captured levels, then runs whatever waited for them.
    async fn finish_capture(
        &self,
        state: &mut BrightnessState,
        readings: Vec<(BrightnessDeviceId, BrightnessReading)>,
        events: &Emitter<BrightnessEvent>,
    ) -> Result<(), ()> {
        let Some(capture) = state.capture.take() else {
            return Ok(());
        };
        apply_captured(state, &capture, readings);
        save_levels(state, &self.config).await;
        state.saved = SavedLevels::Captured;
        match capture.dim {
            Some((reason, value)) => {
                state.dim.insert(reason, value);
                write_dim_level(state, &capture.written);
            }
            None => emit_snapshot(events, state).await?,
        }

        while state.capture.is_none() {
            let Some(command) = state.backlog.pop_front() else {
                break;
            };
            self.handle_dim_command(command, state, events).await?;
        }
        Ok(())
    }

    /// Reads internal brightness files and picks up sysfs backlight changes.
    async fn poll(
        &self,
        state: &mut BrightnessState,
        events: &Emitter<BrightnessEvent>,
        rediscover: bool,
    ) -> Result<(), ()> {
        let mut changed = false;

        let busy = state.busy_ids();
        for device in state.devices.iter_mut() {
            if !device.device.available
                || !device.device.kind.is_internal()
                || device.device.backend != Some("sysfs-logind")
                || busy.contains(&device.device.id)
            {
                continue;
            }

            match device.backend.read(&device.device.id).await {
                Ok(reading) => {
                    let new_percent = clamp_percent(reading.percent);
                    let old = device.device.percent;
                    if (new_percent - old).abs() >= PERCENT_EPSILON {
                        device.device.percent = new_percent;
                        device.device.raw = reading.raw;
                        device.device.max_raw = reading.max_raw;
                        changed = true;
                        if events
                            .send(BrightnessEvent::DeviceChanged {
                                device: device.device.id.clone(),
                                percent: new_percent,
                                old,
                                origin: ChangeOrigin::External,
                            })
                            .await
                            .is_err()
                        {
                            return Err(());
                        }
                    }
                }
                Err(error) => {
                    tracing::debug!(
                        device = %device.device.id,
                        %error,
                        "cannot poll the internal backlight"
                    );
                }
            }
        }

        if changed {
            state.drop_leftover_levels();
        }
        if !rediscover {
            return Ok(());
        }

        let discovered = discover_first(&self.internal).await;
        let source = discovered.as_ref().map(|found| found.source);
        let present: Vec<BrightnessDeviceId> = discovered
            .as_ref()
            .map(|found| found.devices.iter().map(|info| info.id.clone()).collect())
            .unwrap_or_default();

        if let Some(info) = discovered.and_then(|found| found.devices.into_iter().next()) {
            // Discovery already tried the preferred candidates. Rebinding only
            // helps when the device is new or unavailable, or when discovery
            // found a backend that outranks the bound one. Otherwise it would
            // repeat the same probe and read on every tick.
            let needs_bind = match state.index(&info.id) {
                Some(index) => {
                    let device = &state.devices[index];
                    !device.device.available
                        || source.is_some_and(|source| source < device.priority)
                }
                None => true,
            };
            if needs_bind {
                changed |= add_or_rebind(state, &self.internal, info).await;
            }
        }

        for device in state.devices.iter_mut() {
            if device.device.kind.is_internal()
                && device.device.available
                && !present.contains(&device.device.id)
            {
                device.device.available = false;
                changed = true;
                tracing::info!(
                    device = %device.device.id,
                    "internal brightness device disappeared"
                );
            }
        }

        if changed {
            emit_snapshot(events, state).await
        } else {
            Ok(())
        }
    }
}

/// A trailing debounce with a maximum wait. Each new value pushes the deadline
/// back, but never past `max_wait` after the first queued value.
struct Debounce {
    delay: Duration,
    max_wait: Duration,
    deadline: Option<Instant>,
    started: Option<Instant>,
}

impl Debounce {
    fn new(delay: Duration, max_wait: Duration) -> Self {
        Self {
            delay,
            max_wait: max_wait.max(delay),
            deadline: None,
            started: None,
        }
    }

    fn push(&mut self) {
        let now = Instant::now();
        let started = *self.started.get_or_insert(now);
        self.deadline = Some((now + self.delay).min(started + self.max_wait));
    }

    fn clear(&mut self) {
        self.deadline = None;
        self.started = None;
    }
}

/// The displays found by one background discovery.
struct Discovery {
    /// When it began. Its readings may predate any later write.
    started: Instant,
    devices: Vec<BoundDevice>,
}

struct BoundDevice {
    device: BrightnessDevice,
    backend: BrightnessBackendRef,
    priority: usize,
    candidates: Vec<BrightnessCandidate>,
    /// When the last successful write finished.
    written_at: Option<Instant>,
}

impl BoundDevice {
    fn written_since(&self, instant: Instant) -> bool {
        self.written_at.is_some_and(|written| written >= instant)
    }
}

/// The write that runs for a device and the newest value waiting behind it.
/// Only one write runs per device; a newer value replaces the waiting one.
struct WriteSlot {
    running: f64,
    next: Option<(f64, ChangeOrigin)>,
}

/// The result of one device write, sent back to the actor by its task.
struct WriteOutcome {
    id: BrightnessDeviceId,
    target: f64,
    origin: ChangeOrigin,
    /// A fallback backend that took over during the write.
    rebound: Option<Rebound>,
    result: Result<(), BrightnessError>,
    /// After a failed DDC write, a read that shows the display still answers.
    verified: Option<BrightnessReading>,
}

struct Rebound {
    backend: BrightnessBackendRef,
    name: &'static str,
    priority: usize,
    reading: BrightnessReading,
}

/// A restore whose writes are still running. The snapshot file is removed and
/// `Restored` is sent once every device has finished.
struct RestoreBatch {
    outstanding: BTreeSet<BrightnessDeviceId>,
    all_ok: bool,
    missing: bool,
    path: PathBuf,
    keep_snapshot: bool,
}

/// A snapshot whose device reads are still running.
struct Capture {
    /// The dim that starts once the levels are saved.
    dim: Option<(DimReason, f64)>,
    /// Devices written since the reads began. Their readings are out of date,
    /// and the pending dim must not override the newer value.
    written: BTreeSet<BrightnessDeviceId>,
}

/// What the snapshot file holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SavedLevels {
    /// Nothing a restore should apply.
    None,
    /// Levels that were never fully restored: the shell stopped while the
    /// screen was dimmed, or a device did not take its restore. The screen may
    /// still be dim, so the next dim keeps them. A new level from the user
    /// makes them out of date.
    Leftover,
    /// Levels captured by this service for a dim or a snapshot command.
    Captured,
}

struct BrightnessState {
    devices: Vec<BoundDevice>,
    /// The dim requests that are currently active, with the level each one
    /// asked for. The dimmest request wins, and the hardware is restored only
    /// when the map is empty.
    dim: BTreeMap<DimReason, f64>,
    saved: SavedLevels,
    /// User values waiting for the debounce.
    queued: BTreeMap<BrightnessDeviceId, f64>,
    debounce: Debounce,
    slots: BTreeMap<BrightnessDeviceId, WriteSlot>,
    restore: Option<RestoreBatch>,
    write_tx: Sender<WriteOutcome>,
    write_rx: Receiver<WriteOutcome>,
    capture: Option<Capture>,
    /// A search for DDC displays is running.
    discovering: bool,
    /// Another search was requested while one was running.
    discover_again: bool,
    /// Look for DDC displays at the next retry, even if none is unavailable.
    recheck: bool,
    /// Snapshot, dim, and restore commands waiting for the running capture.
    backlog: VecDeque<BrightnessCommand>,
    capture_tx: Sender<Vec<(BrightnessDeviceId, BrightnessReading)>>,
    capture_rx: Receiver<Vec<(BrightnessDeviceId, BrightnessReading)>>,
}

impl Default for BrightnessState {
    fn default() -> Self {
        let (write_tx, write_rx) = async_channel::unbounded();
        let (capture_tx, capture_rx) = async_channel::unbounded();
        Self {
            devices: Vec::new(),
            dim: BTreeMap::new(),
            // A file from an earlier run may exist.
            saved: SavedLevels::Leftover,
            queued: BTreeMap::new(),
            debounce: Debounce::new(Duration::ZERO, Duration::ZERO),
            slots: BTreeMap::new(),
            restore: None,
            write_tx,
            write_rx,
            capture: None,
            discovering: false,
            discover_again: false,
            recheck: false,
            backlog: VecDeque::new(),
            capture_tx,
            capture_rx,
        }
    }
}

impl BrightnessState {
    fn index(&self, id: &BrightnessDeviceId) -> Option<usize> {
        self.devices
            .iter()
            .position(|device| &device.device.id == id)
    }

    /// The newest value that is queued or being written for a device.
    fn pending_for(&self, id: &BrightnessDeviceId) -> Option<f64> {
        if let Some(value) = self.queued.get(id) {
            return Some(*value);
        }
        self.slots
            .get(id)
            .map(|slot| slot.next.map_or(slot.running, |(value, _)| value))
    }

    /// Forgets leftover levels once the brightness was changed on purpose.
    fn drop_leftover_levels(&mut self) {
        if self.dim.is_empty() && self.saved == SavedLevels::Leftover {
            self.saved = SavedLevels::None;
        }
    }

    /// Devices with a queued or running write. Their readings may predate the
    /// write, so polls and discovery leave them alone.
    fn busy_ids(&self) -> BTreeSet<BrightnessDeviceId> {
        self.queued
            .keys()
            .chain(self.slots.keys())
            .cloned()
            .collect()
    }

    fn models(&self) -> Vec<BrightnessDevice> {
        self.devices
            .iter()
            .map(|device| {
                let mut model = device.device.clone();
                model.pending_percent = self.pending_for(&model.id);
                model
            })
            .collect()
    }

    fn all_unavailable(&self) -> bool {
        !self.devices.is_empty() && self.devices.iter().all(|device| !device.device.available)
    }

    fn available_ids(&self) -> Vec<BrightnessDeviceId> {
        self.devices
            .iter()
            .filter(|device| device.device.available)
            .map(|device| device.device.id.clone())
            .collect()
    }
}

async fn add_or_rebind(
    state: &mut BrightnessState,
    candidates: &[BrightnessCandidate],
    info: BrightnessDeviceInfo,
) -> bool {
    let existing = state.index(&info.id);
    if let Some(index) = existing {
        if state.devices[index].device.available {
            // A device that was bound to a fallback backend keeps that backend
            // until it fails. Try the preferred candidates again so a backend
            // that appeared after startup (usually sysfs) takes over.
            if state.devices[index].priority == 0 {
                return false;
            }
            if let Some(bound) = bind_device(info, candidates).await {
                if bound.priority < state.devices[index].priority {
                    state.devices[index] = bound;
                    return true;
                }
            }
            return false;
        }
        // A device that came back gets a fresh backend and its current value.
        if let Some(bound) = bind_device(info, candidates).await {
            state.devices[index] = bound;
            return true;
        }
        return false;
    }

    if let Some(bound) = bind_device(info, candidates).await {
        state.devices.push(bound);
        return true;
    }
    false
}

async fn bind_device(
    info: BrightnessDeviceInfo,
    candidates: &[BrightnessCandidate],
) -> Option<BoundDevice> {
    let bound = resolve_device(&info, candidates).await?;
    let reading = bound.reading;

    Some(BoundDevice {
        device: BrightnessDevice {
            id: info.id,
            kind: info.kind,
            name: info.name,
            connector: info.connector,
            percent: clamp_percent(reading.percent),
            pending_percent: None,
            available: true,
            raw: reading.raw,
            max_raw: reading.max_raw,
            ddc_bus: info.ddc_bus,
            backend: Some(bound.name),
        },
        backend: bound.backend,
        priority: bound.priority,
        candidates: candidates.to_vec(),
        written_at: None,
    })
}

/// Adds external displays discovered in the background and retires devices that
/// disappeared.
fn apply_external(state: &mut BrightnessState, discovery: Discovery) -> bool {
    let Discovery { started, devices } = discovery;
    let found: Vec<BrightnessDeviceId> = devices
        .iter()
        .map(|device| device.device.id.clone())
        .collect();
    let busy = state.busy_ids();
    let mut changed = false;

    for bound in devices {
        match state.index(&bound.device.id) {
            Some(index) => {
                let existing = &mut state.devices[index];
                if !existing.device.available {
                    *existing = bound;
                    changed = true;
                } else if !busy.contains(&existing.device.id)
                    && !existing.written_since(started)
                    && (bound.device.percent - existing.device.percent).abs() >= PERCENT_EPSILON
                {
                    existing.device.percent = bound.device.percent;
                    existing.device.raw = bound.device.raw;
                    existing.device.max_raw = bound.device.max_raw;
                    existing.device.backend = bound.device.backend;
                    changed = true;
                }
            }
            None => {
                state.devices.push(bound);
                changed = true;
            }
        }
    }

    for device in state.devices.iter_mut() {
        if device.device.kind == BrightnessKind::ExternalDdc
            && device.device.available
            && !found.contains(&device.device.id)
            && !device.written_since(started)
        {
            device.device.available = false;
            changed = true;
            tracing::info!(
                device = %device.device.id,
                "external brightness device disappeared"
            );
        }
    }

    changed
}

/// Queues user values behind the debounce and tells the UI about them.
async fn schedule(
    state: &mut BrightnessState,
    targets: Vec<(BrightnessDeviceId, f64)>,
    events: &Emitter<BrightnessEvent>,
) -> Result<(), ()> {
    let mut any = false;

    for (id, target) in targets {
        if let Some(capture) = state.capture.as_mut() {
            capture.written.insert(id.clone());
        }
        state.queued.insert(id.clone(), target);
        if events
            .send(BrightnessEvent::Pending { device: id, target })
            .await
            .is_err()
        {
            return Err(());
        }
        any = true;
    }

    if any {
        state.drop_leftover_levels();
        state.debounce.push();
    } else if state.devices.is_empty() {
        tracing::debug!("no brightness device is available for a set command");
    }

    Ok(())
}

/// Hands the debounced user values to their write slots.
fn flush_queued(state: &mut BrightnessState) {
    state.debounce.clear();
    let writes = std::mem::take(&mut state.queued);
    for (id, target) in writes {
        start_write(state, &id, target, ChangeOrigin::User);
    }
}

/// Starts a write on the device's own task, or replaces the value waiting
/// behind the write that is already running. An unavailable device is tried
/// too, since the write may bring it back.
fn start_write(
    state: &mut BrightnessState,
    id: &BrightnessDeviceId,
    target: f64,
    origin: ChangeOrigin,
) {
    if let Some(slot) = state.slots.get_mut(id) {
        slot.next = Some((target, origin));
        return;
    }
    let Some(index) = state.index(id) else {
        return;
    };
    let device = &state.devices[index];
    let backend = device.backend.clone();
    let priority = device.priority;
    let candidates = device.candidates.clone();
    let verify = device.device.kind == BrightnessKind::ExternalDdc;
    let sender = state.write_tx.clone();
    let task_id = id.clone();
    tokio::spawn(async move {
        let outcome = run_write(
            backend, task_id, priority, candidates, verify, target, origin,
        )
        .await;
        let _ = sender.send(outcome).await;
    });

    state.slots.insert(
        id.clone(),
        WriteSlot {
            running: target,
            next: None,
        },
    );
}

/// One device write with backend fallback. Runs on its own task.
async fn run_write(
    backend: BrightnessBackendRef,
    id: BrightnessDeviceId,
    priority: usize,
    candidates: Vec<BrightnessCandidate>,
    verify: bool,
    target: f64,
    origin: ChangeOrigin,
) -> WriteOutcome {
    let (result, rebound) =
        write_with_fallback(backend.clone(), &id, priority, &candidates, target).await;

    // `DDCRC_VERIFY` means ddcutil sent the write but the monitor did not
    // confirm it. If the display still answers a read, keep it available.
    // After a timeout the display is not answering, so another slow read
    // would only hold the slot longer.
    let verified = match &result {
        Err(error) if verify && *error != BrightnessError::Timeout => {
            let reader = rebound
                .as_ref()
                .map_or(backend, |rebound| rebound.backend.clone());
            reader.read(&id).await.ok()
        }
        _ => None,
    };

    WriteOutcome {
        id,
        target,
        origin,
        rebound,
        result,
        verified,
    }
}

async fn write_with_fallback(
    mut backend: BrightnessBackendRef,
    id: &BrightnessDeviceId,
    mut priority: usize,
    candidates: &[BrightnessCandidate],
    target: f64,
) -> (Result<(), BrightnessError>, Option<Rebound>) {
    let mut rebound = None;
    loop {
        let error = match backend.write(id, target).await {
            Ok(()) => return (Ok(()), rebound),
            Err(error) => error,
        };

        let mut next = None;
        for (next_priority, candidate) in candidates.iter().enumerate().skip(priority + 1) {
            let Ok(candidate_backend) = candidate.create() else {
                continue;
            };
            if !candidate_backend.supports(id) {
                continue;
            }
            if candidate_backend.probe().await.is_err() {
                continue;
            }
            match candidate_backend.read(id).await {
                Ok(reading) => {
                    next = Some(Rebound {
                        backend: candidate_backend,
                        name: candidate.name,
                        priority: next_priority,
                        reading,
                    });
                    break;
                }
                Err(fallback_error) => {
                    tracing::debug!(
                        backend = candidate.name,
                        device = %id,
                        %fallback_error,
                        "brightness fallback read failed"
                    );
                }
            }
        }

        let Some(next) = next else {
            return (Err(error), rebound);
        };
        tracing::warn!(
            device = %id,
            to = next.name,
            %error,
            "brightness backend failed; falling back"
        );
        backend = next.backend.clone();
        priority = next.priority;
        rebound = Some(next);
    }
}

/// Applies every write that has finished and reports them with one snapshot.
async fn finish_writes(
    state: &mut BrightnessState,
    first: WriteOutcome,
    events: &Emitter<BrightnessEvent>,
) -> Result<(), ()> {
    let mut finished = BTreeMap::new();
    let mut next = Some(first);
    while let Some(outcome) = next {
        let id = outcome.id.clone();
        let succeeded = finish_write(state, outcome, events).await?;
        finished.insert(id, succeeded);
        next = state.write_rx.try_recv().ok();
    }

    emit_snapshot(events, state).await?;
    for (id, succeeded) in finished {
        settle_restore(state, &id, succeeded, events).await?;
    }
    Ok(())
}

/// Applies one finished write and starts the value waiting behind it. Returns
/// whether the write succeeded. `Err` means the event channel closed.
async fn finish_write(
    state: &mut BrightnessState,
    outcome: WriteOutcome,
    events: &Emitter<BrightnessEvent>,
) -> Result<bool, ()> {
    let WriteOutcome {
        id,
        target,
        origin,
        rebound,
        result,
        verified,
    } = outcome;
    let slot = state.slots.remove(&id);
    let Some(index) = state.index(&id) else {
        return Ok(false);
    };

    let device = &mut state.devices[index];
    if let Some(rebound) = rebound {
        device.backend = rebound.backend;
        device.priority = rebound.priority;
        device.device.backend = Some(rebound.name);
        device.device.raw = rebound.reading.raw;
        device.device.max_raw = rebound.reading.max_raw;
    }
    let old = device.device.percent;

    let succeeded = match result {
        Ok(()) => {
            device.written_at = Some(Instant::now());
            device.device.percent = target;
            device.device.available = true;
            device.device.raw = device
                .device
                .max_raw
                .map(|max| raw_for(device.device.kind, target, max));
            events
                .send(BrightnessEvent::DeviceChanged {
                    device: id.clone(),
                    percent: target,
                    old,
                    origin,
                })
                .await
                .map_err(|_| ())?;
            true
        }
        Err(error) => {
            tracing::warn!(device = %id, %error, "brightness write failed");
            match verified {
                Some(reading) => {
                    device.device.available = true;
                    device.device.percent = clamp_percent(reading.percent);
                    device.device.raw = reading.raw;
                    device.device.max_raw = reading.max_raw;
                    tracing::info!(
                        device = %id,
                        percent = reading.percent,
                        "brightness write did not verify; the display still responds"
                    );
                }
                None => {
                    device.device.available = false;
                }
            }
            false
        }
    };

    // The newest value is always tried, even after a failure: a restore that
    // waits behind a dim that timed out must not be lost.
    if let Some((next, next_origin)) = slot.and_then(|slot| slot.next) {
        start_write(state, &id, next, next_origin);
    }
    if !state.devices[index].device.available && state.all_unavailable() {
        tracing::warn!("every brightness device is unavailable");
        events
            .send(BrightnessEvent::Unavailable)
            .await
            .map_err(|_| ())?;
    }

    Ok(succeeded)
}

/// Counts a finished write toward the running restore, and completes the
/// restore once every device has settled.
async fn settle_restore(
    state: &mut BrightnessState,
    id: &BrightnessDeviceId,
    succeeded: bool,
    events: &Emitter<BrightnessEvent>,
) -> Result<(), ()> {
    // A newer write for the device decides the outcome.
    if state.slots.contains_key(id) {
        return Ok(());
    }
    let Some(batch) = state.restore.as_mut() else {
        return Ok(());
    };
    if !batch.outstanding.remove(id) {
        return Ok(());
    }
    batch.all_ok &= succeeded;
    if !batch.outstanding.is_empty() {
        return Ok(());
    }
    let Some(batch) = state.restore.take() else {
        return Ok(());
    };
    complete_restore(state, batch, events).await
}

async fn complete_restore(
    state: &mut BrightnessState,
    batch: RestoreBatch,
    events: &Emitter<BrightnessEvent>,
) -> Result<(), ()> {
    if batch.missing || !batch.all_ok {
        state.saved = SavedLevels::Leftover;
    } else if !batch.keep_snapshot {
        if let Err(error) = snapshot::remove(&batch.path).await {
            tracing::warn!(%error, "cannot remove the brightness snapshot");
        }
    }
    events.send(BrightnessEvent::Restored).await.map_err(|_| ())
}

/// How long a snapshot waits for one device's reading before it uses the last
/// known value.
const SNAPSHOT_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// Reads every idle device on a background task. `finish_capture` saves the
/// levels when the readings arrive.
fn start_capture(state: &mut BrightnessState, dim: Option<(DimReason, f64)>) {
    let busy = state.busy_ids();
    let reads: Vec<_> = state
        .devices
        .iter()
        .filter(|device| device.device.available && !busy.contains(&device.device.id))
        .map(|device| read_for_capture(device.backend.clone(), device.device.id.clone()))
        .collect();
    let sender = state.capture_tx.clone();
    tokio::spawn(async move {
        let readings = futures_util::future::join_all(reads).await;
        let _ = sender.send(readings.into_iter().flatten().collect()).await;
    });
    state.capture = Some(Capture {
        dim,
        written: BTreeSet::new(),
    });
}

async fn read_for_capture(
    backend: BrightnessBackendRef,
    id: BrightnessDeviceId,
) -> Option<(BrightnessDeviceId, BrightnessReading)> {
    let error = match tokio::time::timeout(SNAPSHOT_READ_TIMEOUT, backend.read(&id)).await {
        Ok(Ok(reading)) => return Some((id, reading)),
        Ok(Err(error)) => error,
        Err(_) => BrightnessError::Timeout,
    };
    tracing::debug!(
        device = %id,
        %error,
        "cannot read a brightness device for the snapshot"
    );
    None
}

fn apply_captured(
    state: &mut BrightnessState,
    capture: &Capture,
    readings: Vec<(BrightnessDeviceId, BrightnessReading)>,
) {
    for (id, reading) in readings {
        if capture.written.contains(&id) {
            continue;
        }
        if let Some(index) = state.index(&id) {
            let device = &mut state.devices[index].device;
            device.percent = clamp_percent(reading.percent);
            device.raw = reading.raw;
            device.max_raw = reading.max_raw;
        }
    }
}

/// Writes the current levels to the snapshot file. A device with a write on
/// the way is saved at the value it is moving to.
async fn save_levels(state: &BrightnessState, config: &BrightnessServiceConfig) {
    let Some(path) = &config.snapshot_path else {
        tracing::warn!("no brightness snapshot path is configured");
        return;
    };
    let available: Vec<BrightnessDevice> = state
        .models()
        .into_iter()
        .filter(|device| device.available)
        .map(|mut device| {
            if let Some(pending) = device.pending_percent.take() {
                device.percent = pending;
                device.raw = device.max_raw.map(|max| raw_for(device.kind, pending, max));
            }
            device
        })
        .collect();
    let file = BrightnessSnapshotFile::from_devices(&available, snapshot::now());
    if let Err(error) = snapshot::save(path, &file).await {
        tracing::warn!(%error, "cannot write the brightness snapshot");
    }
}

fn raw_for(kind: BrightnessKind, percent: f64, max: u32) -> u32 {
    if kind.is_internal() {
        raw_from_percent(percent, max)
    } else {
        linear_raw_from_percent(percent, max)
    }
}

async fn dim(
    state: &mut BrightnessState,
    config: &BrightnessServiceConfig,
    reason: DimReason,
    value: f64,
) {
    // A restore that is still writing is superseded, and must not remove the
    // snapshot this dim relies on.
    state.restore = None;

    let value = clamp_percent(value);
    if state.dim.is_empty() {
        let leftover = match &config.snapshot_path {
            Some(path) if state.saved == SavedLevels::Leftover => {
                snapshot::load(path).await.ok().flatten().is_some()
            }
            _ => false,
        };
        if !leftover {
            start_capture(state, Some((reason, value)));
            return;
        }
    }

    state.dim.insert(reason, value);
    write_dim_level(state, &BTreeSet::new());
}

/// Writes the dimmest requested level to every available device not in `skip`.
fn write_dim_level(state: &mut BrightnessState, skip: &BTreeSet<BrightnessDeviceId>) {
    let Some(target) = dim_target(&state.dim) else {
        return;
    };
    for id in state.available_ids() {
        if !skip.contains(&id) {
            start_write(state, &id, target, ChangeOrigin::Automatic);
        }
    }
}

/// The dimmest active request. Two sources that want different levels must not
/// fight over the hardware.
fn dim_target(dim: &BTreeMap<DimReason, f64>) -> Option<f64> {
    dim.values().copied().reduce(f64::min).map(clamp_percent)
}

async fn restore(
    state: &mut BrightnessState,
    config: &BrightnessServiceConfig,
    reason: DimReason,
    events: &Emitter<BrightnessEvent>,
) -> Result<(), ()> {
    let was_dimmed = state.dim.remove(&reason).is_some();
    if !was_dimmed && (!state.dim.is_empty() || state.saved == SavedLevels::None) {
        tracing::debug!(%reason, "ignoring a restore for a screen that is not dimmed");
        return Ok(());
    }

    // Another source still wants the screen dimmed. Keep the snapshot and
    // reapply the dimmest remaining level instead of restoring the hardware.
    if let Some(target) = dim_target(&state.dim) {
        tracing::debug!(%reason, target, "keeping the screen dimmed for another reason");
        write_dim_level(state, &BTreeSet::new());
        return Ok(());
    }
    let Some(path) = &config.snapshot_path else {
        tracing::warn!("no brightness snapshot path is configured");
        return Ok(());
    };
    state.saved = SavedLevels::None;
    let file = match snapshot::load(path).await {
        Ok(Some(file)) => file,
        Ok(None) => {
            tracing::info!("there is no brightness snapshot to restore");
            return Ok(());
        }
        Err(error) => {
            tracing::warn!(%error, "cannot read the brightness snapshot");
            return Ok(());
        }
    };

    let mut batch = RestoreBatch {
        outstanding: BTreeSet::new(),
        all_ok: true,
        missing: false,
        path: path.clone(),
        keep_snapshot: config.keep_snapshot,
    };

    for entry in &file.devices {
        let Some(index) = find_entry(state, entry) else {
            batch.missing = true;
            tracing::warn!(
                device = %entry.id,
                "the snapshot device is not present; keeping its entry"
            );
            continue;
        };
        if !state.devices[index].device.available {
            batch.missing = true;
            tracing::warn!(
                device = %entry.id,
                "the snapshot device is unavailable; keeping its entry"
            );
            continue;
        }

        let id = state.devices[index].device.id.clone();
        start_write(
            state,
            &id,
            clamp_percent(entry.percent),
            ChangeOrigin::Restore,
        );
        batch.outstanding.insert(id);
    }

    if batch.outstanding.is_empty() {
        state.restore = None;
        return complete_restore(state, batch, events).await;
    }
    state.restore = Some(batch);
    Ok(())
}

/// Finds the device a snapshot entry belongs to. An I2C bus number alone is not
/// enough: buses are renumbered, so it could name a different monitor.
fn find_entry(state: &BrightnessState, entry: &BrightnessSnapshotEntry) -> Option<usize> {
    state
        .devices
        .iter()
        .position(|device| entry.matches(&device.device))
        .or_else(|| {
            state
                .devices
                .iter()
                .position(|device| entry.matches_connector(&device.device))
        })
}

async fn emit_snapshot(
    events: &Emitter<BrightnessEvent>,
    state: &BrightnessState,
) -> Result<(), ()> {
    events
        .send(BrightnessEvent::Snapshot(state.models()))
        .await
        .map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::brightness::backend::test_support::{fake_candidate, FakeBrightnessBackend};
    use crate::event::Event;

    fn info(name: &str) -> BrightnessDeviceInfo {
        BrightnessDeviceInfo::internal(name)
    }

    fn config() -> BrightnessServiceConfig {
        BrightnessServiceConfig {
            debounce: Duration::from_millis(10),
            poll_interval: Duration::from_millis(50),
            ddc_timeout: Duration::from_millis(100),
            command_timeout: Duration::from_millis(100),
            ..BrightnessServiceConfig::default()
        }
    }

    async fn wait_for<F>(events: &Receiver<Event>, mut test: F) -> Event
    where
        F: FnMut(&Event) -> bool,
    {
        loop {
            let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
                .await
                .expect("timed out waiting for a brightness event")
                .expect("the event channel closed");
            if test(&event) {
                return event;
            }
        }
    }

    fn service(
        backend: Arc<FakeBrightnessBackend>,
        config: BrightnessServiceConfig,
    ) -> BrightnessService {
        BrightnessService::with_candidates(
            vec![fake_candidate(backend)],
            Vec::new(),
            Vec::new(),
            config,
        )
    }

    #[tokio::test]
    async fn startup_reports_the_internal_device() {
        let backend =
            FakeBrightnessBackend::new("sysfs-logind", vec![info("intel_backlight")]).arc();
        backend
            .set_value(
                &BrightnessDeviceId::Backlight("intel_backlight".into()),
                40.0,
            )
            .await;

        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let task = tokio::spawn(service(backend, config()).run(command_rx, event_tx));

        let event = wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Snapshot(_)))
        })
        .await;
        match event {
            Event::Brightness(BrightnessEvent::Snapshot(devices)) => {
                assert_eq!(devices.len(), 1);
                assert_eq!(devices[0].percent, 40.0);
                assert!(devices[0].available);
            }
            other => panic!("unexpected event {other:?}"),
        }

        drop(commands);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn rapid_sets_merge_to_the_latest_value() {
        let backend =
            FakeBrightnessBackend::new("sysfs-logind", vec![info("intel_backlight")]).arc();
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let task = tokio::spawn(service(backend.clone(), config()).run(command_rx, event_tx));

        let _ = wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Snapshot(_)))
        })
        .await;

        for value in [30.0, 40.0, 55.0] {
            commands.send(BrightnessCommand::Set(value)).await.unwrap();
        }

        wait_for(&event_rx, |event| {
            matches!(
                event,
                Event::Brightness(BrightnessEvent::DeviceChanged {
                    origin: ChangeOrigin::User,
                    ..
                })
            )
        })
        .await;

        let writes = backend.writes().await;
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].1, 55.0);

        drop(commands);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_continuous_drag_still_writes() {
        let backend =
            FakeBrightnessBackend::new("sysfs-logind", vec![info("intel_backlight")]).arc();
        let mut config = config();
        config.debounce = Duration::from_millis(50);
        config.debounce_max_wait = Duration::from_millis(100);
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let task = tokio::spawn(service(backend.clone(), config).run(command_rx, event_tx));

        let _ = wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Snapshot(_)))
        })
        .await;

        // A value every 10 ms never leaves a 50 ms gap.
        for step in 0..40 {
            commands
                .send(BrightnessCommand::Set(f64::from(step)))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let writes = backend.writes().await;
        assert!(writes.len() >= 2, "only {} writes", writes.len());

        drop(commands);
        task.await.unwrap();
    }

    #[test]
    fn the_debounce_never_waits_past_the_maximum() {
        let mut debounce = Debounce::new(Duration::from_millis(50), Duration::from_millis(100));
        debounce.push();
        let first = debounce.started.unwrap();
        for _ in 0..5 {
            debounce.push();
        }
        assert!(debounce.deadline.unwrap() <= first + Duration::from_millis(100));
        debounce.clear();
        assert!(debounce.deadline.is_none());
    }

    #[tokio::test]
    async fn two_rapid_steps_move_twice() {
        let backend =
            FakeBrightnessBackend::new("sysfs-logind", vec![info("intel_backlight")]).arc();
        backend
            .set_value(
                &BrightnessDeviceId::Backlight("intel_backlight".into()),
                40.0,
            )
            .await;

        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let task = tokio::spawn(service(backend.clone(), config()).run(command_rx, event_tx));

        let _ = wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Snapshot(_)))
        })
        .await;

        commands.send(BrightnessCommand::Step(5.0)).await.unwrap();
        commands.send(BrightnessCommand::Step(5.0)).await.unwrap();

        wait_for(&event_rx, |event| {
            matches!(
                event,
                Event::Brightness(BrightnessEvent::DeviceChanged {
                    origin: ChangeOrigin::User,
                    ..
                })
            )
        })
        .await;

        let writes = backend.writes().await;
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].1, 50.0);

        drop(commands);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn values_clamp_to_zero_and_one_hundred() {
        let backend =
            FakeBrightnessBackend::new("sysfs-logind", vec![info("intel_backlight")]).arc();
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let task = tokio::spawn(service(backend.clone(), config()).run(command_rx, event_tx));

        let _ = wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Snapshot(_)))
        })
        .await;

        commands.send(BrightnessCommand::Set(-5.0)).await.unwrap();
        wait_for(&event_rx, |event| {
            matches!(
                event,
                Event::Brightness(BrightnessEvent::DeviceChanged { percent: 0.0, .. })
            )
        })
        .await;

        commands.send(BrightnessCommand::Set(500.0)).await.unwrap();
        wait_for(&event_rx, |event| {
            matches!(
                event,
                Event::Brightness(BrightnessEvent::DeviceChanged { percent: 100.0, .. })
            )
        })
        .await;

        drop(commands);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_failing_device_does_not_stop_the_other_one() {
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        // Two command devices show that the first-device rule applies only to
        // internal panels.
        let device_a = BrightnessDeviceInfo::command("Desk lamp");
        let device_b = BrightnessDeviceInfo::command("Wall light");
        let backend = FakeBrightnessBackend::new("command", vec![device_a, device_b]).arc();
        backend
            .failing
            .lock()
            .await
            .insert(BrightnessDeviceId::Named("Desk lamp".into()));

        let service = BrightnessService::with_candidates(
            Vec::new(),
            Vec::new(),
            vec![fake_candidate(backend.clone())],
            config(),
        );
        let task = tokio::spawn(service.run(command_rx, event_tx));

        let _ = wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Snapshot(_)))
        })
        .await;

        commands.send(BrightnessCommand::Set(20.0)).await.unwrap();

        wait_for(&event_rx, |event| {
            matches!(
                event,
                Event::Brightness(BrightnessEvent::DeviceChanged {
                    origin: ChangeOrigin::User,
                    ..
                })
            )
        })
        .await;

        let writes = backend.writes().await;
        assert!(writes.iter().any(|(id, value)| id
            == &BrightnessDeviceId::Named("Wall light".into())
            && *value == 20.0));
        assert!(writes
            .iter()
            .any(|(id, _)| id == &BrightnessDeviceId::Named("Desk lamp".into())));

        drop(commands);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_ddc_write_failure_keeps_the_device_when_the_read_succeeds() {
        let id = BrightnessDeviceId::Ddc {
            bus: 7,
            display: "display-7".into(),
        };
        let info = BrightnessDeviceInfo {
            id: id.clone(),
            kind: BrightnessKind::ExternalDdc,
            name: "display-7".into(),
            connector: None,
            ddc_bus: Some(7),
        };
        let backend = FakeBrightnessBackend::new("ddcutil", vec![info]).arc();
        backend.set_value(&id, 42.0).await;
        backend.failing.lock().await.insert(id.clone());

        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let service = BrightnessService::with_candidates(
            Vec::new(),
            vec![fake_candidate(backend)],
            Vec::new(),
            config(),
        );
        let task = tokio::spawn(service.run(command_rx, event_tx));

        wait_for(&event_rx, |event| match event {
            Event::Brightness(BrightnessEvent::Snapshot(devices)) => {
                devices.iter().any(|device| device.id == id)
            }
            _ => false,
        })
        .await;

        commands.send(BrightnessCommand::Set(20.0)).await.unwrap();

        wait_for(&event_rx, |event| match event {
            Event::Brightness(BrightnessEvent::Snapshot(devices)) => devices
                .iter()
                .any(|device| device.id == id && device.available && device.percent == 42.0),
            _ => false,
        })
        .await;

        drop(commands);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn dim_snapshots_then_dims_every_device() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("snapshot.json");
        let mut config = config();
        config.snapshot_path = Some(path.clone());

        let info_a = BrightnessDeviceInfo::command("Desk lamp");
        let info_b = BrightnessDeviceInfo::command("Wall light");
        let backend = FakeBrightnessBackend::new("command", vec![info_a, info_b]).arc();
        backend
            .set_value(&BrightnessDeviceId::Named("Desk lamp".into()), 70.0)
            .await;
        backend
            .set_value(&BrightnessDeviceId::Named("Wall light".into()), 60.0)
            .await;

        let service = BrightnessService::with_candidates(
            Vec::new(),
            Vec::new(),
            vec![fake_candidate(backend.clone())],
            config,
        );
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let task = tokio::spawn(service.run(command_rx, event_tx));

        let _ = wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Snapshot(_)))
        })
        .await;

        commands
            .send(BrightnessCommand::Dim {
                value: 10.0,
                reason: DimReason::Idle,
            })
            .await
            .unwrap();
        wait_for(&event_rx, |event| {
            matches!(
                event,
                Event::Brightness(BrightnessEvent::DeviceChanged {
                    origin: ChangeOrigin::Automatic,
                    percent: 10.0,
                    ..
                })
            )
        })
        .await;

        let snapshot = snapshot::load(&path).await.unwrap().unwrap();
        assert_eq!(snapshot.devices.len(), 2);
        assert!(snapshot
            .devices
            .iter()
            .all(|entry| entry.percent == 70.0 || entry.percent == 60.0));

        let writes = backend.writes().await;
        assert!(writes.iter().any(|(_, value)| *value == 10.0));

        drop(commands);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn dim_reasons_hold_the_screen_dim_until_the_last_one_restores() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("snapshot.json");
        let mut config = config();
        config.snapshot_path = Some(path.clone());

        let id = BrightnessDeviceId::Named("Desk lamp".into());
        let backend =
            FakeBrightnessBackend::new("command", vec![BrightnessDeviceInfo::command("Desk lamp")])
                .arc();
        backend.set_value(&id, 70.0).await;

        let service = BrightnessService::with_candidates(
            Vec::new(),
            Vec::new(),
            vec![fake_candidate(backend.clone())],
            config,
        );
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let task = tokio::spawn(service.run(command_rx, event_tx));

        let _ = wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Snapshot(_)))
        })
        .await;

        commands
            .send(BrightnessCommand::Dim {
                value: 20.0,
                reason: DimReason::Lock,
            })
            .await
            .unwrap();
        wait_for(&event_rx, |event| {
            matches!(
                event,
                Event::Brightness(BrightnessEvent::DeviceChanged {
                    origin: ChangeOrigin::Automatic,
                    percent: 20.0,
                    ..
                })
            )
        })
        .await;

        // A second source dims further. The snapshot was captured once.
        commands
            .send(BrightnessCommand::Dim {
                value: 10.0,
                reason: DimReason::Idle,
            })
            .await
            .unwrap();
        wait_for(&event_rx, |event| {
            matches!(
                event,
                Event::Brightness(BrightnessEvent::DeviceChanged {
                    origin: ChangeOrigin::Automatic,
                    percent: 10.0,
                    ..
                })
            )
        })
        .await;

        // The idle source resumes while the lock is still up: the screen stays
        // dimmed at the dimmest remaining request.
        commands
            .send(BrightnessCommand::Restore {
                reason: DimReason::Idle,
            })
            .await
            .unwrap();
        wait_for(&event_rx, |event| {
            matches!(
                event,
                Event::Brightness(BrightnessEvent::DeviceChanged {
                    origin: ChangeOrigin::Automatic,
                    percent: 20.0,
                    ..
                })
            )
        })
        .await;
        assert!(snapshot::load(&path).await.unwrap().is_some());
        assert!(!backend
            .writes()
            .await
            .iter()
            .any(|(_, value)| *value == 70.0));

        commands
            .send(BrightnessCommand::Restore {
                reason: DimReason::Lock,
            })
            .await
            .unwrap();
        wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Restored))
        })
        .await;

        assert!(backend
            .writes()
            .await
            .iter()
            .any(|(_, value)| *value == 70.0));
        assert_eq!(snapshot::load(&path).await.unwrap(), None);

        drop(commands);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn restore_applies_entries_and_removes_the_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("snapshot.json");
        let mut config = config();
        config.snapshot_path = Some(path.clone());

        let id = BrightnessDeviceId::Named("Desk lamp".into());
        let file = BrightnessSnapshotFile {
            created: 1,
            devices: vec![BrightnessSnapshotEntry {
                id: id.stable_id(),
                kind: "command".to_string(),
                percent: 65.0,
                raw: None,
                bus: None,
                connector: None,
                value: None,
            }],
        };
        snapshot::save(&path, &file).await.unwrap();

        let backend =
            FakeBrightnessBackend::new("command", vec![BrightnessDeviceInfo::command("Desk lamp")])
                .arc();
        let service = BrightnessService::with_candidates(
            Vec::new(),
            Vec::new(),
            vec![fake_candidate(backend.clone())],
            config,
        );
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let task = tokio::spawn(service.run(command_rx, event_tx));

        let _ = wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Snapshot(_)))
        })
        .await;

        commands
            .send(BrightnessCommand::Restore {
                reason: DimReason::Idle,
            })
            .await
            .unwrap();
        wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Restored))
        })
        .await;

        let writes = backend.writes().await;
        assert!(writes
            .iter()
            .any(|(written, value)| written == &id && *value == 65.0));
        assert_eq!(snapshot::load(&path).await.unwrap(), None);

        drop(commands);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn restore_keeps_the_snapshot_when_a_device_is_missing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("snapshot.json");
        let mut config = config();
        config.snapshot_path = Some(path.clone());

        let file = BrightnessSnapshotFile {
            created: 1,
            devices: vec![
                BrightnessSnapshotEntry {
                    id: "command:Desk lamp".to_string(),
                    kind: "command".to_string(),
                    percent: 65.0,
                    raw: None,
                    bus: None,
                    connector: None,
                    value: None,
                },
                BrightnessSnapshotEntry {
                    id: "command:Missing lamp".to_string(),
                    kind: "command".to_string(),
                    percent: 30.0,
                    raw: None,
                    bus: None,
                    connector: None,
                    value: None,
                },
            ],
        };
        snapshot::save(&path, &file).await.unwrap();

        let backend =
            FakeBrightnessBackend::new("command", vec![BrightnessDeviceInfo::command("Desk lamp")])
                .arc();
        let service = BrightnessService::with_candidates(
            Vec::new(),
            Vec::new(),
            vec![fake_candidate(backend)],
            config,
        );
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let task = tokio::spawn(service.run(command_rx, event_tx));

        let _ = wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Snapshot(_)))
        })
        .await;

        commands
            .send(BrightnessCommand::Restore {
                reason: DimReason::Idle,
            })
            .await
            .unwrap();
        wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Restored))
        })
        .await;

        assert!(snapshot::load(&path).await.unwrap().is_some());

        drop(commands);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn an_external_file_change_uses_the_external_origin() {
        let backend =
            FakeBrightnessBackend::new("sysfs-logind", vec![info("intel_backlight")]).arc();
        let id = BrightnessDeviceId::Backlight("intel_backlight".into());
        backend.set_value(&id, 40.0).await;

        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let task = tokio::spawn(service(backend.clone(), config()).run(command_rx, event_tx));

        let _ = wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Snapshot(_)))
        })
        .await;

        backend.set_value(&id, 70.0).await;

        let event = wait_for(&event_rx, |event| {
            matches!(
                event,
                Event::Brightness(BrightnessEvent::DeviceChanged {
                    origin: ChangeOrigin::External,
                    ..
                })
            )
        })
        .await;
        match event {
            Event::Brightness(BrightnessEvent::DeviceChanged { percent, .. }) => {
                assert_eq!(percent, 70.0);
            }
            other => panic!("unexpected event {other:?}"),
        }

        drop(commands);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn an_available_device_moves_to_the_preferred_backend() {
        let preferred =
            FakeBrightnessBackend::new("sysfs-logind", vec![info("intel_backlight")]).arc();
        let fallback =
            FakeBrightnessBackend::new("brightnessctl", vec![info("intel_backlight")]).arc();
        let candidates = vec![fake_candidate(preferred), fake_candidate(fallback.clone())];

        // The device was bound while the preferred backend was missing, so it
        // sits on the second candidate.
        let bound = bind_device(info("intel_backlight"), &[fake_candidate(fallback)])
            .await
            .unwrap();
        let mut state = BrightnessState {
            devices: vec![BoundDevice {
                priority: 1,
                candidates: candidates.clone(),
                ..bound
            }],
            ..BrightnessState::default()
        };

        assert!(add_or_rebind(&mut state, &candidates, info("intel_backlight")).await);
        assert_eq!(state.devices[0].device.backend, Some("sysfs-logind"));
        assert_eq!(state.devices[0].priority, 0);
    }

    #[tokio::test]
    async fn polling_does_not_rebind_a_device_on_its_fallback_backend() {
        // The preferred backend sees no devices, so the panel binds to the
        // fallback. Later polls must not probe and read the fallback again.
        let preferred = FakeBrightnessBackend::new("sysfs-logind", Vec::new()).arc();
        let fallback =
            FakeBrightnessBackend::new("brightnessctl", vec![info("intel_backlight")]).arc();
        let service = BrightnessService::with_candidates(
            vec![fake_candidate(preferred), fake_candidate(fallback.clone())],
            Vec::new(),
            Vec::new(),
            config(),
        );
        let (event_tx, event_rx) = async_channel::unbounded::<Event>();
        let event_tx = Emitter::from(event_tx);
        let mut state = BrightnessState::default();

        service.discover_local(&mut state).await;
        assert_eq!(state.devices[0].device.backend, Some("brightnessctl"));
        let reads = fallback.read_count().await;

        for _ in 0..3 {
            service.poll(&mut state, &event_tx, true).await.unwrap();
        }

        assert_eq!(fallback.read_count().await, reads);
        assert_eq!(state.devices[0].device.backend, Some("brightnessctl"));
        drop(event_rx);
    }

    fn lamps(backend: Arc<FakeBrightnessBackend>, path: PathBuf) -> BrightnessService {
        let mut config = config();
        config.snapshot_path = Some(path);
        BrightnessService::with_candidates(
            Vec::new(),
            Vec::new(),
            vec![fake_candidate(backend)],
            config,
        )
    }

    fn lamp(name: &str) -> BrightnessDeviceId {
        BrightnessDeviceId::Named(name.into())
    }

    #[tokio::test]
    async fn a_hung_device_does_not_hold_up_sets_dims_or_the_other_device() {
        let directory = tempfile::tempdir().unwrap();
        let backend = FakeBrightnessBackend::new(
            "command",
            vec![
                BrightnessDeviceInfo::command("Desk lamp"),
                BrightnessDeviceInfo::command("Wall light"),
            ],
        )
        .arc();
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let service = lamps(backend.clone(), directory.path().join("snapshot.json"));
        let task = tokio::spawn(service.run(command_rx, event_tx));
        wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Snapshot(_)))
        })
        .await;

        backend.hanging.lock().await.insert(lamp("Desk lamp"));
        let mut changed_to = Vec::new();
        for command in [
            BrightnessCommand::Set(20.0),
            BrightnessCommand::Set(30.0),
            BrightnessCommand::Dim {
                value: 10.0,
                reason: DimReason::Idle,
            },
        ] {
            commands.send(command).await.unwrap();
            let event = wait_for(&event_rx, |event| {
                matches!(
                    event,
                    Event::Brightness(BrightnessEvent::DeviceChanged { device, .. })
                        if *device == lamp("Wall light")
                )
            })
            .await;
            if let Event::Brightness(BrightnessEvent::DeviceChanged { percent, .. }) = event {
                changed_to.push(percent);
            }
        }
        assert_eq!(changed_to, [20.0, 30.0, 10.0]);

        drop(commands);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_newer_value_stays_pending_while_an_older_one_is_written() {
        let mut backend =
            FakeBrightnessBackend::new("command", vec![BrightnessDeviceInfo::command("Desk lamp")]);
        backend.write_delay = Duration::from_millis(300);
        let backend = backend.arc();
        let directory = tempfile::tempdir().unwrap();
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let service = lamps(backend.clone(), directory.path().join("snapshot.json"));
        let task = tokio::spawn(service.run(command_rx, event_tx));
        wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Snapshot(_)))
        })
        .await;

        // 20 starts writing; 30 and then 40 wait behind it.
        for value in [20.0, 30.0, 40.0] {
            commands.send(BrightnessCommand::Set(value)).await.unwrap();
            tokio::time::sleep(Duration::from_millis(40)).await;
        }

        let mut seen = Vec::new();
        while seen.len() < 2 {
            if let Event::Brightness(BrightnessEvent::Snapshot(devices)) =
                wait_for(&event_rx, |event| {
                    matches!(event, Event::Brightness(BrightnessEvent::Snapshot(_)))
                })
                .await
            {
                seen.push((devices[0].percent, devices[0].pending_percent));
            }
        }
        assert_eq!(seen, [(20.0, Some(40.0)), (40.0, None)]);
        assert_eq!(backend.writes().await.len(), 2);

        drop(commands);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_restore_right_after_a_dim_wins() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("snapshot.json");
        let mut backend =
            FakeBrightnessBackend::new("command", vec![BrightnessDeviceInfo::command("Desk lamp")]);
        backend.write_delay = Duration::from_millis(300);
        let backend = backend.arc();
        backend.set_value(&lamp("Desk lamp"), 70.0).await;
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let task = tokio::spawn(lamps(backend.clone(), path.clone()).run(command_rx, event_tx));

        // The restore arrives while the dim is still reading the old levels.
        commands
            .send(BrightnessCommand::Dim {
                value: 10.0,
                reason: DimReason::Idle,
            })
            .await
            .unwrap();
        commands
            .send(BrightnessCommand::Restore {
                reason: DimReason::Idle,
            })
            .await
            .unwrap();
        wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Restored))
        })
        .await;
        assert_eq!(
            backend.writes().await.last(),
            Some(&(lamp("Desk lamp"), 70.0))
        );
        assert_eq!(snapshot::load(&path).await.unwrap(), None);

        drop(commands);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_corrupt_snapshot_does_not_stop_the_service() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("snapshot.json");
        tokio::fs::write(&path, "not json").await.unwrap();
        let backend =
            FakeBrightnessBackend::new("command", vec![BrightnessDeviceInfo::command("Desk lamp")])
                .arc();
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let task = tokio::spawn(lamps(backend, path).run(command_rx, event_tx));

        commands
            .send(BrightnessCommand::Restore {
                reason: DimReason::Idle,
            })
            .await
            .unwrap();
        commands.send(BrightnessCommand::Set(20.0)).await.unwrap();
        wait_for(&event_rx, |event| {
            matches!(
                event,
                Event::Brightness(BrightnessEvent::DeviceChanged { percent: 20.0, .. })
            )
        })
        .await;

        drop(commands);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_shared_bus_number_does_not_match_a_snapshot_entry() {
        let monitor = |display: &str| BrightnessDeviceInfo {
            id: BrightnessDeviceId::Ddc {
                bus: 7,
                display: display.into(),
            },
            kind: BrightnessKind::ExternalDdc,
            name: display.into(),
            connector: Some(display.into()),
            ddc_bus: Some(7),
        };
        let bound = |display: &'static str| async move {
            let info = monitor(display);
            let backend = FakeBrightnessBackend::new("ddcutil", vec![info.clone()]).arc();
            bind_device(info, &[fake_candidate(backend)]).await.unwrap()
        };
        let entry = BrightnessSnapshotEntry::from_device(&bound("DP-1").await.device);
        let mut state = BrightnessState::default();
        state.devices.push(bound("HDMI-A-1").await);
        assert_eq!(find_entry(&state, &entry), None);
        state.devices.push(bound("DP-1").await);
        assert_eq!(find_entry(&state, &entry), Some(1));
    }

    #[tokio::test]
    async fn a_dim_after_a_user_change_saves_the_current_level() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("snapshot.json");
        let backend =
            FakeBrightnessBackend::new("command", vec![BrightnessDeviceInfo::command("Desk lamp")])
                .arc();
        backend.set_value(&lamp("Desk lamp"), 20.0).await;
        let bound = bind_device(
            BrightnessDeviceInfo::command("Desk lamp"),
            &[fake_candidate(backend.clone())],
        )
        .await
        .unwrap();
        // A file left by an earlier run.
        let file = BrightnessSnapshotFile::from_devices(&[bound.device], 1);
        snapshot::save(&path, &file).await.unwrap();

        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let task = tokio::spawn(lamps(backend.clone(), path.clone()).run(command_rx, event_tx));
        for command in [
            BrightnessCommand::Set(80.0),
            BrightnessCommand::Restore {
                reason: DimReason::Idle,
            },
            BrightnessCommand::Dim {
                value: 10.0,
                reason: DimReason::Idle,
            },
            BrightnessCommand::Restore {
                reason: DimReason::Idle,
            },
        ] {
            commands.send(command).await.unwrap();
        }
        wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Restored))
        })
        .await;
        let writes = backend.writes().await;
        assert!(writes.iter().all(|(_, value)| *value != 20.0));
        assert_eq!(writes.last(), Some(&(lamp("Desk lamp"), 80.0)));

        drop(commands);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn the_first_dim_after_a_crash_keeps_the_saved_levels() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("snapshot.json");
        let file = BrightnessSnapshotFile {
            created: 1,
            devices: Vec::new(),
        };
        snapshot::save(&path, &file).await.unwrap();
        let mut config = config();
        config.snapshot_path = Some(path);

        let mut state = BrightnessState::default();
        dim(&mut state, &config, DimReason::Idle, 10.0).await;
        assert!(state.capture.is_none());

        let mut state = BrightnessState {
            saved: SavedLevels::None,
            ..BrightnessState::default()
        };
        dim(&mut state, &config, DimReason::Idle, 10.0).await;
        assert!(state.capture.is_some());
    }

    #[tokio::test]
    async fn a_discovery_older_than_a_write_does_not_undo_it() {
        let info = BrightnessDeviceInfo {
            id: BrightnessDeviceId::Ddc {
                bus: 7,
                display: "DP-1".into(),
            },
            kind: BrightnessKind::ExternalDdc,
            name: "DP-1".into(),
            connector: Some("DP-1".into()),
            ddc_bus: Some(7),
        };
        let backend = FakeBrightnessBackend::new("ddcutil", vec![info.clone()]).arc();
        let candidates = [fake_candidate(backend)];
        let bind = || async { bind_device(info.clone(), &candidates).await.unwrap() };

        let started = Instant::now();
        let mut state = BrightnessState::default();
        let mut written = bind().await;
        written.device.percent = 80.0;
        written.written_at = Some(Instant::now());
        state.devices.push(written);

        let stale = Discovery {
            started,
            devices: vec![bind().await],
        };
        assert!(!apply_external(&mut state, stale));
        assert_eq!(state.devices[0].device.percent, 80.0);

        tokio::time::sleep(Duration::from_millis(5)).await;
        let fresh = Discovery {
            started: Instant::now(),
            devices: vec![bind().await],
        };
        assert!(apply_external(&mut state, fresh));
        assert_eq!(state.devices[0].device.percent, 50.0);
    }

    #[tokio::test]
    async fn a_monitor_connected_after_startup_appears() {
        let drm = tempfile::tempdir().unwrap();
        let connector = drm.path().join("card1-DP-1");
        std::fs::create_dir(&connector).unwrap();
        std::fs::write(connector.join("status"), "disconnected\n").unwrap();

        let id = BrightnessDeviceId::Ddc {
            bus: 7,
            display: "DP-1".into(),
        };
        let info = BrightnessDeviceInfo {
            id: id.clone(),
            kind: BrightnessKind::ExternalDdc,
            name: "DP-1".into(),
            connector: Some("DP-1".into()),
            ddc_bus: Some(7),
        };
        let status = connector.join("status");
        let candidate = BrightnessCandidate::new("ddcutil", move || {
            let connected = std::fs::read_to_string(&status).unwrap() == "connected\n";
            let infos = connected.then(|| info.clone()).into_iter().collect();
            Ok(FakeBrightnessBackend::new("ddcutil", infos).arc() as BrightnessBackendRef)
        });
        let mut config = config();
        config.drm_root = drm.path().to_path_buf();
        let service =
            BrightnessService::with_candidates(Vec::new(), vec![candidate], Vec::new(), config);
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let task = tokio::spawn(service.run(command_rx, event_tx));
        wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Snapshot(_)))
        })
        .await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        std::fs::write(connector.join("status"), "connected\n").unwrap();
        wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Snapshot(devices))
                if devices.iter().any(|device| device.id == id))
        })
        .await;

        drop(commands);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn only_one_external_discovery_runs_at_a_time() {
        let backend = FakeBrightnessBackend::new("ddcutil", Vec::new()).arc();
        let service = BrightnessService::with_candidates(
            Vec::new(),
            vec![fake_candidate(backend)],
            Vec::new(),
            config(),
        );
        let (sender, receiver) = async_channel::unbounded();
        let mut state = BrightnessState::default();
        service.request_external_discovery(&mut state, &sender);
        service.request_external_discovery(&mut state, &sender);
        assert!(state.discover_again);
        receiver.recv().await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(receiver.is_empty());
    }

    #[tokio::test]
    async fn no_devices_reports_an_empty_snapshot() {
        let backend = FakeBrightnessBackend::new("sysfs-logind", Vec::new()).arc();
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let task = tokio::spawn(service(backend, config()).run(command_rx, event_tx));

        let event = wait_for(&event_rx, |event| {
            matches!(event, Event::Brightness(BrightnessEvent::Snapshot(_)))
        })
        .await;
        assert!(matches!(
            event,
            Event::Brightness(BrightnessEvent::Snapshot(devices)) if devices.is_empty()
        ));

        drop(commands);
        task.await.unwrap();
    }
}
