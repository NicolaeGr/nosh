//! The session lock service.
//!
//! Forwards logind's `Lock` and `Unlock` to the UI, keeps `LockedHint` in step
//! with the UI's lock, and holds a sleep `delay` inhibitor that it releases
//! only once the screen is locked. A missing logind does not stop the shell,
//! because the UI can still lock itself; the service retries with a backoff.

use std::sync::Arc;
use std::time::Duration;

use async_channel::Receiver;
use tokio::time::Instant;

use crate::backoff::{Backoff, RetryPolicy};
use crate::event::Emitter;
use crate::service::{seed, stop_task};
use crate::session_lock::backend::{SessionLockBackendRef, SessionLockSignal, SleepInhibitor};
use crate::session_lock::logind::LogindSessionLockBackend;
use crate::session_lock::{SessionLockCommand, SessionLockEvent};

/// How long a suspend waits for the lock before it goes ahead anyway. logind
/// caps a delay inhibitor at `InhibitDelayMaxSec`, 5 s by default.
const SLEEP_LOCK_TIMEOUT: Duration = Duration::from_secs(4);

pub struct SessionLockService {
    backend: SessionLockBackendRef,
    retry: RetryPolicy,
    sleep_lock_timeout: Duration,
}

/// What the service knows across reconnects.
#[derive(Default)]
struct State {
    /// The UI's last report.
    locked: bool,
    /// The last `Unavailable` was sent and nothing has worked since.
    reported_unavailable: bool,
}

enum SessionEnd {
    /// The command queue or the event channel closed.
    Shutdown,
    /// The logind watch stopped.
    Lost,
}

impl SessionLockService {
    pub fn from_env() -> Self {
        Self::with_backend(Arc::new(LogindSessionLockBackend::new()))
    }

    pub fn with_backend(backend: SessionLockBackendRef) -> Self {
        Self {
            backend,
            retry: RetryPolicy::default(),
            sleep_lock_timeout: SLEEP_LOCK_TIMEOUT,
        }
    }

    /// Runs until the command queue or the event receiver closes.
    pub async fn run(
        self,
        commands: Receiver<SessionLockCommand>,
        events: impl Into<Emitter<SessionLockEvent>>,
    ) {
        let events = events.into();
        let mut state = State::default();
        let mut backoff = Backoff::new(self.retry, seed());

        loop {
            match self.backend.probe().await {
                Ok(()) => {
                    state.reported_unavailable = false;
                    match self.session(&commands, &events, &mut state).await {
                        SessionEnd::Shutdown => return,
                        // A watch that ran for a while starts the backoff over.
                        SessionEnd::Lost => backoff.reset(),
                    }
                }
                Err(error) => {
                    if !state.reported_unavailable {
                        tracing::warn!(
                            backend = self.backend.name(),
                            %error,
                            "logind lock requests are unavailable"
                        );
                    }
                }
            }

            if !state.reported_unavailable {
                state.reported_unavailable = true;
                if events.send(SessionLockEvent::Unavailable).await.is_err() {
                    return;
                }
            }
            if wait_tracking(&commands, &mut state, backoff.next_delay()).await {
                return;
            }
        }
    }

    /// One logind connection: forwards signals and handles sleep.
    async fn session(
        &self,
        commands: &Receiver<SessionLockCommand>,
        events: &Emitter<SessionLockEvent>,
        state: &mut State,
    ) -> SessionEnd {
        let (signal_tx, signals) = async_channel::unbounded();
        let backend = Arc::clone(&self.backend);
        let mut watcher = tokio::spawn(async move { backend.watch(signal_tx).await });

        let mut inhibitor = self.inhibit().await;
        self.set_hint(state.locked).await;
        // Set while a suspend waits for the lock.
        let mut sleep_deadline: Option<Instant> = None;

        let end = loop {
            let deadline = sleep_deadline;
            tokio::select! {
                command = commands.recv() => {
                    let Ok(command) = command else {
                        break SessionEnd::Shutdown;
                    };
                    let locked = command == SessionLockCommand::Locked;
                    state.locked = locked;
                    if locked && sleep_deadline.take().is_some() {
                        tracing::debug!("the screen is locked, letting the suspend continue");
                        inhibitor = None;
                    }
                    self.set_hint(locked).await;
                }
                signal = signals.recv() => {
                    let Ok(signal) = signal else {
                        break SessionEnd::Lost;
                    };
                    match signal {
                        SessionLockSignal::Lock => {
                            if events.send(SessionLockEvent::Lock).await.is_err() {
                                break SessionEnd::Shutdown;
                            }
                        }
                        SessionLockSignal::Unlock => {
                            if events.send(SessionLockEvent::Unlock).await.is_err() {
                                break SessionEnd::Shutdown;
                            }
                        }
                        SessionLockSignal::PrepareForSleep(true) => {
                            if state.locked {
                                inhibitor = None;
                            } else {
                                // The UI answers with `Locked`, also when it
                                // already holds a lock the service missed.
                                if events.send(SessionLockEvent::Lock).await.is_err() {
                                    break SessionEnd::Shutdown;
                                }
                                if inhibitor.is_some() {
                                    sleep_deadline = Some(Instant::now() + self.sleep_lock_timeout);
                                }
                            }
                        }
                        SessionLockSignal::PrepareForSleep(false) => {
                            sleep_deadline = None;
                            if inhibitor.is_none() {
                                inhibitor = self.inhibit().await;
                            }
                        }
                    }
                }
                _ = sleep_until(deadline), if deadline.is_some() => {
                    tracing::warn!("the screen did not lock in time, the system sleeps anyway");
                    sleep_deadline = None;
                    inhibitor = None;
                }
                _ = events.closed() => break SessionEnd::Shutdown,
            }
        };

        drop(inhibitor);
        if watcher.is_finished() {
            if let Ok(Err(error)) = watcher.await {
                tracing::warn!(%error, "the logind lock watch stopped");
            }
        } else {
            stop_task(&mut watcher).await;
        }
        end
    }

    async fn inhibit(&self) -> Option<SleepInhibitor> {
        match self.backend.inhibit_sleep().await {
            Ok(inhibitor) => Some(inhibitor),
            Err(error) => {
                tracing::warn!(%error, "cannot delay sleep, the screen may not lock before suspend");
                None
            }
        }
    }

    async fn set_hint(&self, locked: bool) {
        if let Err(error) = self.backend.set_locked_hint(locked).await {
            tracing::debug!(%error, locked, "cannot set logind's LockedHint");
        }
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Waits for `duration` while recording the UI's lock reports. Returns true
/// when the command queue closed.
async fn wait_tracking(
    commands: &Receiver<SessionLockCommand>,
    state: &mut State,
    duration: Duration,
) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return false,
            command = commands.recv() => match command {
                Ok(command) => state.locked = command == SessionLockCommand::Locked,
                Err(_) => return true,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::BackendError;
    use crate::event::Event;
    use crate::session_lock::backend::SessionLockBackend;
    use async_channel::Sender;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;

    struct FakeBackend {
        signals: Mutex<Option<Sender<SessionLockSignal>>>,
        available: AtomicBool,
        probes: AtomicUsize,
        inhibitors: Arc<AtomicUsize>,
        hints: Mutex<Vec<bool>>,
    }

    /// Counts held inhibitors, like a logind fd that is released on drop.
    struct Held(Arc<AtomicUsize>);

    impl Drop for Held {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl FakeBackend {
        fn new(available: bool) -> Arc<Self> {
            Arc::new(Self {
                signals: Mutex::new(None),
                available: AtomicBool::new(available),
                probes: AtomicUsize::new(0),
                inhibitors: Arc::new(AtomicUsize::new(0)),
                hints: Mutex::new(Vec::new()),
            })
        }

        async fn push(&self, signal: SessionLockSignal) {
            let sender = self.signals.lock().unwrap().clone().expect("watching");
            sender.send(signal).await.unwrap();
        }

        fn held(&self) -> usize {
            self.inhibitors.load(Ordering::SeqCst)
        }

        async fn watching(&self) {
            while self.signals.lock().unwrap().is_none() {
                tokio::task::yield_now().await;
            }
        }
    }

    #[async_trait::async_trait]
    impl SessionLockBackend for FakeBackend {
        fn name(&self) -> &'static str {
            "fake"
        }

        async fn probe(&self) -> Result<(), BackendError> {
            self.probes.fetch_add(1, Ordering::SeqCst);
            if self.available.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(BackendError::Unavailable("no logind".to_string()))
            }
        }

        async fn watch(&self, signals: Sender<SessionLockSignal>) -> Result<(), BackendError> {
            *self.signals.lock().unwrap() = Some(signals);
            std::future::pending::<()>().await;
            Ok(())
        }

        async fn inhibit_sleep(&self) -> Result<SleepInhibitor, BackendError> {
            self.inhibitors.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Held(Arc::clone(&self.inhibitors))))
        }

        async fn set_locked_hint(&self, locked: bool) -> Result<(), BackendError> {
            self.hints.lock().unwrap().push(locked);
            Ok(())
        }
    }

    async fn next_lock(rx: &Receiver<Event>) -> SessionLockEvent {
        loop {
            if let Event::SessionLock(event) = rx.recv().await.unwrap() {
                return event;
            }
        }
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    fn start(backend: Arc<FakeBackend>) -> (Sender<SessionLockCommand>, Receiver<Event>) {
        let (command_tx, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        let mut service = SessionLockService::with_backend(backend);
        service.retry = RetryPolicy {
            initial: Duration::from_millis(5),
            max: Duration::from_millis(5),
            jitter: false,
        };
        service.sleep_lock_timeout = Duration::from_millis(200);
        tokio::spawn(service.run(command_rx, event_tx));
        (command_tx, event_rx)
    }

    #[tokio::test]
    async fn logind_requests_reach_the_event_stream() {
        let backend = FakeBackend::new(true);
        let (_commands, events) = start(backend.clone());
        backend.watching().await;

        backend.push(SessionLockSignal::Lock).await;
        assert_eq!(next_lock(&events).await, SessionLockEvent::Lock);
    }

    #[tokio::test]
    async fn a_missing_logind_reports_unavailable_once_and_retries() {
        let backend = FakeBackend::new(false);
        let (_commands, events) = start(backend.clone());

        assert_eq!(next_lock(&events).await, SessionLockEvent::Unavailable);
        while backend.probes.load(Ordering::SeqCst) < 3 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(events.try_recv().is_err(), "Unavailable is sent once");

        backend.available.store(true, Ordering::SeqCst);
        backend.watching().await;
        backend.push(SessionLockSignal::Lock).await;
        assert_eq!(next_lock(&events).await, SessionLockEvent::Lock);
    }

    #[tokio::test]
    async fn sleep_waits_for_the_lock() {
        let backend = FakeBackend::new(true);
        let (commands, events) = start(backend.clone());
        backend.watching().await;
        settle().await;
        assert_eq!(backend.held(), 1);

        backend.push(SessionLockSignal::PrepareForSleep(true)).await;
        assert_eq!(next_lock(&events).await, SessionLockEvent::Lock);
        settle().await;
        assert_eq!(backend.held(), 1, "the suspend waits for the lock");

        commands.send(SessionLockCommand::Locked).await.unwrap();
        settle().await;
        assert_eq!(backend.held(), 0);
        assert_eq!(backend.hints.lock().unwrap().last(), Some(&true));

        backend
            .push(SessionLockSignal::PrepareForSleep(false))
            .await;
        settle().await;
        assert_eq!(
            backend.held(),
            1,
            "the inhibitor is taken again after resume"
        );
    }

    #[tokio::test]
    async fn sleep_while_locked_does_not_wait() {
        let backend = FakeBackend::new(true);
        let (commands, events) = start(backend.clone());
        backend.watching().await;
        commands.send(SessionLockCommand::Locked).await.unwrap();
        settle().await;

        backend.push(SessionLockSignal::PrepareForSleep(true)).await;
        settle().await;
        assert_eq!(backend.held(), 0);
        assert!(
            events.try_recv().is_err(),
            "no lock request when already locked"
        );
    }

    #[tokio::test]
    async fn a_lock_that_never_comes_releases_the_suspend() {
        let backend = FakeBackend::new(true);
        let (_commands, events) = start(backend.clone());
        backend.watching().await;
        settle().await;

        backend.push(SessionLockSignal::PrepareForSleep(true)).await;
        assert_eq!(next_lock(&events).await, SessionLockEvent::Lock);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(backend.held(), 0);
    }

    #[tokio::test]
    async fn the_hint_follows_the_ui() {
        let backend = FakeBackend::new(true);
        let (commands, _events) = start(backend.clone());
        backend.watching().await;
        commands.send(SessionLockCommand::Locked).await.unwrap();
        commands.send(SessionLockCommand::Unlocked).await.unwrap();
        settle().await;
        assert_eq!(*backend.hints.lock().unwrap(), vec![false, true, false]);
    }
}
