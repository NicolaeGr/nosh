//! The authentication service.
//!
//! The service runs one password check at a time on a blocking thread. A
//! request that arrives while a check runs is refused at once rather than
//! queued, so a slow PAM stack cannot stall later prompts. A check that takes
//! longer than the configured timeout is reported as failed and abandoned on
//! its thread, because a PAM call cannot be cancelled. A wrong-password
//! lockout keeps a script from guessing.
//!
//! Order the PAM stack with the password module first; see [`crate::auth::pam`].

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_channel::Receiver;
use tokio::task::{JoinError, JoinHandle};

use crate::auth::backend::{AuthBackendRef, PamBackend};
use crate::auth::model::{AuthFailure, AuthRequest, AuthResult};
use crate::auth::AuthCommand;
use crate::auth::AuthEvent;
use crate::event::Emitter;

/// Abandoned checks that may still hang before new ones are refused, so a
/// stuck stack cannot use up the blocking threads.
const MAX_STALLED: usize = 3;

#[derive(Debug, Clone)]
pub struct AuthServiceConfig {
    /// The PAM service stack.
    pub service: String,
    /// Use the `login` stack when the configured service file is missing.
    pub allow_fallback: bool,
    /// Wrong passwords before the next try is rejected. Zero turns the lockout
    /// off.
    pub lockout_attempts: u32,
    /// How long the first lockout lasts. Each further lockout before a
    /// success lasts twice as long, up to 32 times this.
    pub lockout: Duration,
    /// How long one check may take before it is reported as failed. Shorter
    /// than the 30 seconds the lock screen waits, so the reply arrives first.
    pub timeout: Duration,
}

impl Default for AuthServiceConfig {
    fn default() -> Self {
        Self {
            service: "nosh-auth".to_string(),
            allow_fallback: true,
            lockout_attempts: 5,
            lockout: Duration::from_secs(30),
            timeout: Duration::from_secs(25),
        }
    }
}

pub struct AuthService {
    backend: AuthBackendRef,
    config: AuthServiceConfig,
}

/// What a check's thread returns: the result and the messages PAM sent.
type Outcome = (Result<(), AuthFailure>, Vec<String>);

/// The check that is running.
struct Check {
    request_id: u64,
    worker: JoinHandle<Outcome>,
    deadline: tokio::time::Instant,
}

enum Finished {
    Done(Result<Outcome, JoinError>),
    TimedOut,
}

/// Waits for the running check to end or time out, or forever when none runs.
async fn wait(check: &mut Option<Check>) -> Finished {
    let Some(check) = check else {
        return std::future::pending().await;
    };
    match tokio::time::timeout_at(check.deadline, &mut check.worker).await {
        Ok(joined) => Finished::Done(joined),
        Err(_) => Finished::TimedOut,
    }
}

impl AuthService {
    pub fn from_env_with(config: AuthServiceConfig) -> Self {
        let backend = Arc::new(PamBackend::new(&config.service, config.allow_fallback));
        Self { backend, config }
    }

    pub fn with_backend(backend: AuthBackendRef, config: AuthServiceConfig) -> Self {
        Self { backend, config }
    }

    /// Runs until the command receiver closes or the event receiver is dropped.
    pub async fn run(self, commands: Receiver<AuthCommand>, events: impl Into<Emitter<AuthEvent>>) {
        let events = events.into();
        // The probe loads libpam and may scan the Nix store, so it runs off the
        // async workers.
        let backend = Arc::clone(&self.backend);
        let probe = tokio::task::spawn_blocking(move || backend.probe())
            .await
            .unwrap_or_else(|error| {
                Err(crate::error::BackendError::Unavailable(format!(
                    "the probe stopped: {error}"
                )))
            });
        let available = match probe {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(
                    backend = self.backend.name(),
                    %error,
                    "password prompts are unavailable"
                );
                false
            }
        };

        let mut attempts = Attempts::new(self.config.lockout_attempts, self.config.lockout);
        let mut check: Option<Check> = None;
        let mut stalled: Vec<JoinHandle<Outcome>> = Vec::new();

        loop {
            let result = tokio::select! {
                command = commands.recv() => {
                    let Ok(AuthCommand::Authenticate {
                        request_id,
                        username,
                        password,
                    }) = command
                    else {
                        return;
                    };
                    stalled.retain(|worker| !worker.is_finished());

                    if !available {
                        AuthResult::failed(request_id, "Password prompts are unavailable")
                    } else if check.is_some() {
                        AuthResult::failed(request_id, "Another password check is still running")
                    } else if stalled.len() >= MAX_STALLED {
                        AuthResult::failed(request_id, "The password check is not responding")
                    } else if let Some(remaining) = attempts.remaining(Instant::now()) {
                        AuthResult::failed(
                            request_id,
                            format!(
                                "Too many attempts. Try again in {} seconds.",
                                remaining.as_secs().max(1)
                            ),
                        )
                    } else {
                        let backend = Arc::clone(&self.backend);
                        let request = AuthRequest { username, password };
                        let worker = tokio::task::spawn_blocking(move || {
                            let mut messages = Vec::new();
                            let result = backend.authenticate(&request, &mut messages);
                            (result, messages)
                        });
                        check = Some(Check {
                            request_id,
                            worker,
                            deadline: tokio::time::Instant::now() + self.config.timeout,
                        });
                        continue;
                    }
                }
                finished = wait(&mut check) => {
                    let Some(Check { request_id, worker, .. }) = check.take() else {
                        continue;
                    };
                    match finished {
                        Finished::Done(outcome) => conclude(&mut attempts, request_id, outcome),
                        Finished::TimedOut => {
                            tracing::warn!(
                                timeout = ?self.config.timeout,
                                "the password check did not finish in time, abandoning it"
                            );
                            stalled.push(worker);
                            AuthResult::failed(request_id, "The password check took too long")
                        }
                    }
                }
            };

            if events.send(AuthEvent::Finished(result)).await.is_err() {
                return;
            }
        }
    }
}

/// Turns a finished check into its result and updates the lockout.
fn conclude(
    attempts: &mut Attempts,
    request_id: u64,
    outcome: Result<Outcome, JoinError>,
) -> AuthResult {
    let (result, messages) = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            tracing::warn!(%error, "the PAM worker stopped");
            return AuthResult::failed(request_id, "The password check did not finish");
        }
    };

    let reply = match result {
        Ok(()) => {
            attempts.succeeded();
            AuthResult::success(request_id)
        }
        Err(AuthFailure::Rejected(message)) => {
            attempts.failed(Instant::now());
            AuthResult::failed(request_id, message)
        }
        Err(AuthFailure::Error(message)) => {
            tracing::warn!(%message, "the password check failed");
            AuthResult::failed(request_id, message)
        }
    };
    reply.with_messages(messages)
}

/// The most times a lockout doubles: 30 seconds grow to 16 minutes.
const MAX_DOUBLINGS: u32 = 5;

/// Wrong-password accounting. Every `limit` wrong passwords lock the service,
/// and each lockout before the next success lasts twice as long as the last.
struct Attempts {
    failures: u32,
    limit: u32,
    lockout: Duration,
    lockouts: u32,
    locked_until: Option<Instant>,
}

impl Attempts {
    fn new(limit: u32, lockout: Duration) -> Self {
        Self {
            failures: 0,
            limit,
            lockout,
            lockouts: 0,
            locked_until: None,
        }
    }

    fn succeeded(&mut self) {
        self.failures = 0;
        self.lockouts = 0;
        self.locked_until = None;
    }

    fn failed(&mut self, now: Instant) {
        self.failures += 1;
        if self.limit > 0 && self.failures >= self.limit {
            self.failures = 0;
            let factor = 1u32 << self.lockouts.min(MAX_DOUBLINGS);
            self.lockouts = self.lockouts.saturating_add(1);
            self.locked_until = Some(now + self.lockout * factor);
        }
    }

    /// The remaining lockout, or `None` when another attempt is allowed.
    fn remaining(&mut self, now: Instant) -> Option<Duration> {
        let until = self.locked_until?;
        if now >= until {
            self.locked_until = None;
            return None;
        }
        Some(until - now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::model::Secret;
    use crate::auth::AuthEvent;
    use crate::event::Event;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    struct FakeBackend {
        password: Mutex<String>,
        calls: AtomicUsize,
        /// The password "slow" waits here until the sender sends or drops.
        gate: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl FakeBackend {
        fn new(password: &str) -> Arc<Self> {
            Arc::new(Self {
                password: Mutex::new(password.to_string()),
                calls: AtomicUsize::new(0),
                gate: Mutex::new(None),
            })
        }

        fn gated(password: &str) -> (Arc<Self>, std::sync::mpsc::Sender<()>) {
            let (release, gate) = std::sync::mpsc::channel();
            let backend = Self::new(password);
            *backend.gate.lock().unwrap() = Some(gate);
            (backend, release)
        }
    }

    impl crate::auth::backend::AuthBackend for FakeBackend {
        fn name(&self) -> &'static str {
            "fake"
        }

        fn probe(&self) -> Result<(), crate::error::BackendError> {
            Ok(())
        }

        fn authenticate(
            &self,
            request: &AuthRequest,
            messages: &mut Vec<String>,
        ) -> Result<(), AuthFailure> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            messages.push("Place your finger on the reader".to_string());
            if request.password.as_bytes() == b"slow" {
                if let Some(gate) = self.gate.lock().unwrap().as_ref() {
                    let _ = gate.recv();
                }
            }
            if request.password.as_bytes() == b"broken" {
                Err(AuthFailure::Error("System error".to_string()))
            } else if request.password.as_bytes() == self.password.lock().unwrap().as_bytes() {
                Ok(())
            } else {
                Err(AuthFailure::Rejected("Authentication failure".to_string()))
            }
        }
    }

    fn config() -> AuthServiceConfig {
        AuthServiceConfig {
            lockout_attempts: 3,
            lockout: Duration::from_secs(30),
            ..AuthServiceConfig::default()
        }
    }

    fn request(id: u64, password: &str) -> AuthCommand {
        AuthCommand::Authenticate {
            request_id: id,
            username: "user".to_string(),
            password: Secret::new(password),
        }
    }

    async fn next_result(rx: &mut Receiver<Event>) -> AuthResult {
        loop {
            if let Event::Auth(AuthEvent::Finished(result)) = rx.recv().await.unwrap() {
                return result;
            }
        }
    }

    #[tokio::test]
    async fn a_correct_password_succeeds() {
        let backend = FakeBackend::new("secret");
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, mut event_rx) = async_channel::unbounded();
        tokio::spawn(AuthService::with_backend(backend, config()).run(command_rx, event_tx));

        commands.send(request(7, "secret")).await.unwrap();
        let result = next_result(&mut event_rx).await;
        assert!(result.is_success());
        assert_eq!(result.request_id, 7);
    }

    #[tokio::test]
    async fn a_wrong_password_reports_the_backend_message() {
        let backend = FakeBackend::new("secret");
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, mut event_rx) = async_channel::unbounded();
        tokio::spawn(AuthService::with_backend(backend, config()).run(command_rx, event_tx));

        commands.send(request(1, "wrong")).await.unwrap();
        let result = next_result(&mut event_rx).await;
        assert!(!result.is_success());
        assert_eq!(result.error.as_deref(), Some("Authentication failure"));
    }

    #[tokio::test]
    async fn repeated_failures_lock_the_service() {
        let backend = FakeBackend::new("secret");
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, mut event_rx) = async_channel::unbounded();
        let backend_ref: crate::auth::backend::AuthBackendRef = backend.clone();
        tokio::spawn(AuthService::with_backend(backend_ref, config()).run(command_rx, event_tx));

        for id in 0..3 {
            commands.send(request(id, "wrong")).await.unwrap();
            let _ = next_result(&mut event_rx).await;
        }

        commands.send(request(3, "secret")).await.unwrap();
        let result = next_result(&mut event_rx).await;
        assert!(!result.is_success());
        assert_eq!(backend.calls.load(Ordering::SeqCst), 3);
        assert!(result.error.unwrap().contains("Too many attempts"));
    }

    #[tokio::test]
    async fn the_backend_messages_come_with_the_result() {
        let backend = FakeBackend::new("secret");
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, mut event_rx) = async_channel::unbounded();
        tokio::spawn(AuthService::with_backend(backend, config()).run(command_rx, event_tx));

        commands.send(request(1, "secret")).await.unwrap();
        let result = next_result(&mut event_rx).await;
        assert_eq!(result.messages, ["Place your finger on the reader"]);
    }

    #[tokio::test]
    async fn a_request_during_a_check_is_refused_at_once() {
        let (backend, release) = FakeBackend::gated("secret");
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, mut event_rx) = async_channel::unbounded();
        tokio::spawn(AuthService::with_backend(backend, config()).run(command_rx, event_tx));

        commands.send(request(1, "slow")).await.unwrap();
        commands.send(request(2, "secret")).await.unwrap();
        let busy = next_result(&mut event_rx).await;
        assert_eq!(busy.request_id, 2);
        assert_eq!(
            busy.error.as_deref(),
            Some("Another password check is still running")
        );

        release.send(()).unwrap();
        let first = next_result(&mut event_rx).await;
        assert_eq!(first.request_id, 1);
        assert_eq!(first.error.as_deref(), Some("Authentication failure"));
    }

    #[tokio::test]
    async fn a_check_that_hangs_times_out_and_frees_the_service() {
        let (backend, release) = FakeBackend::gated("secret");
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, mut event_rx) = async_channel::unbounded();
        let config = AuthServiceConfig {
            timeout: Duration::from_millis(50),
            ..config()
        };
        tokio::spawn(AuthService::with_backend(backend, config).run(command_rx, event_tx));

        commands.send(request(1, "slow")).await.unwrap();
        let stuck = next_result(&mut event_rx).await;
        assert_eq!(stuck.request_id, 1);
        assert_eq!(
            stuck.error.as_deref(),
            Some("The password check took too long")
        );

        commands.send(request(2, "secret")).await.unwrap();
        let next = next_result(&mut event_rx).await;
        assert_eq!(next.request_id, 2);
        assert!(next.is_success());
        drop(release);
    }

    #[tokio::test]
    async fn errors_that_are_not_wrong_passwords_do_not_lock() {
        let backend = FakeBackend::new("secret");
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, mut event_rx) = async_channel::unbounded();
        tokio::spawn(AuthService::with_backend(backend, config()).run(command_rx, event_tx));

        for id in 0..5 {
            commands.send(request(id, "broken")).await.unwrap();
            let result = next_result(&mut event_rx).await;
            assert_eq!(result.error.as_deref(), Some("System error"));
        }

        commands.send(request(5, "secret")).await.unwrap();
        assert!(next_result(&mut event_rx).await.is_success());
    }

    #[test]
    fn a_lockout_expires() {
        let start = Instant::now();
        let mut attempts = Attempts::new(2, Duration::from_secs(30));
        attempts.failed(start);
        assert_eq!(attempts.remaining(start), None);
        attempts.failed(start);

        assert_eq!(attempts.remaining(start), Some(Duration::from_secs(30)));
        let later = start + Duration::from_secs(30);
        assert_eq!(attempts.remaining(later), None);
        // One more wrong password does not lock again right away.
        attempts.failed(later);
        assert_eq!(attempts.remaining(later), None);
    }

    #[test]
    fn each_lockout_lasts_twice_as_long_up_to_a_cap() {
        let mut now = Instant::now();
        let mut attempts = Attempts::new(1, Duration::from_secs(30));
        let mut lengths = Vec::new();
        for _ in 0..8 {
            attempts.failed(now);
            let length = attempts.remaining(now).unwrap();
            lengths.push(length.as_secs());
            now += length;
        }
        assert_eq!(lengths, [30, 60, 120, 240, 480, 960, 960, 960]);
    }

    #[test]
    fn a_success_resets_the_count_and_the_escalation() {
        let now = Instant::now();
        let mut attempts = Attempts::new(2, Duration::from_secs(30));
        attempts.failed(now);
        attempts.failed(now);
        attempts.succeeded();
        assert_eq!(attempts.remaining(now), None);

        attempts.failed(now);
        assert_eq!(attempts.remaining(now), None);
        attempts.failed(now);
        assert_eq!(attempts.remaining(now), Some(Duration::from_secs(30)));
    }

    #[test]
    fn a_zero_limit_never_locks() {
        let now = Instant::now();
        let mut attempts = Attempts::new(0, Duration::from_secs(30));
        for _ in 0..100 {
            attempts.failed(now);
        }
        assert_eq!(attempts.remaining(now), None);
    }

    #[tokio::test]
    async fn an_unavailable_backend_fails_every_request() {
        struct Missing;

        impl crate::auth::backend::AuthBackend for Missing {
            fn name(&self) -> &'static str {
                "missing"
            }

            fn probe(&self) -> Result<(), crate::error::BackendError> {
                Err(crate::error::BackendError::Unavailable("gone".to_string()))
            }

            fn authenticate(
                &self,
                _request: &AuthRequest,
                _messages: &mut Vec<String>,
            ) -> Result<(), AuthFailure> {
                panic!("the backend must not be called when it is unavailable");
            }
        }

        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, mut event_rx) = async_channel::unbounded();
        tokio::spawn(
            AuthService::with_backend(Arc::new(Missing), config()).run(command_rx, event_tx),
        );

        commands.send(request(9, "secret")).await.unwrap();
        let result = next_result(&mut event_rx).await;
        assert_eq!(
            result.error.as_deref(),
            Some("Password prompts are unavailable")
        );
    }
}
