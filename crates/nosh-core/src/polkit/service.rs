//! The polkit agent service.
//!
//! Registers one agent with polkitd, forwards prompts to the UI, and relays
//! passwords to the helper session that owns the dialog.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use async_channel::{Receiver, Sender, TrySendError};
use tokio::sync::oneshot;

use crate::auth::model::Secret;
use crate::event::Emitter;
use crate::polkit::agent::{PolkitAgentBackend, POLKIT_AGENT_PATH};
use crate::polkit::backend::PolkitBackendRef;
use crate::polkit::model::{AgentRequest, PolkitEvent, PolkitPrompt};
use crate::polkit::PolkitCommand;

pub struct PolkitService {
    backend: PolkitBackendRef,
}

impl PolkitService {
    pub fn from_env() -> Self {
        Self {
            backend: Arc::new(PolkitAgentBackend::new()),
        }
    }

    pub fn with_backend(backend: PolkitBackendRef) -> Self {
        Self { backend }
    }

    /// Runs until the command receiver closes or the agent request channel
    /// closes.
    pub async fn run(
        self,
        commands: Receiver<PolkitCommand>,
        events: impl Into<Emitter<PolkitEvent>>,
    ) {
        let events = events.into();
        let (requests_tx, requests) = async_channel::unbounded();
        if let Err(error) = self
            .backend
            .register(POLKIT_AGENT_PATH, &locale(), requests_tx)
            .await
        {
            tracing::warn!(
                backend = self.backend.name(),
                %error,
                "the polkit authentication agent is unavailable"
            );
            let _ = events.send(PolkitEvent::Unavailable).await;
            return;
        }

        let mut sessions = Sessions::default();
        'service: loop {
            let out = tokio::select! {
                request = requests.recv() => match request {
                    Ok(request) => sessions.request(request),
                    Err(_) => break 'service,
                },
                command = commands.recv() => match command {
                    Ok(command) => sessions.command(command),
                    Err(_) => break 'service,
                },
            };
            for event in out {
                if events.send(event).await.is_err() {
                    break 'service;
                }
            }
        }

        if let Err(error) = self.backend.unregister(POLKIT_AGENT_PATH).await {
            tracing::warn!(%error, "the polkit agent was not unregistered");
        }
    }
}

/// How many cancels for unknown cookies are remembered. polkitd may cancel a
/// request whose `Begin` has not reached the service yet.
const EARLY_CANCELS: usize = 16;

/// The open requests. The card shows one at a time and later ones wait in a
/// queue, so a new request never replaces a card the user is typing into.
#[derive(Default)]
struct Sessions {
    /// One password channel per live helper session, shown or queued.
    /// Dropping a channel makes its helper session stop.
    pending: HashMap<String, Sender<Secret>>,
    /// Requests waiting for the card, oldest first.
    queue: VecDeque<(PolkitPrompt, oneshot::Sender<()>)>,
    /// The cookie the card shows. It stays set after a failure until the user
    /// closes the card, so the failure is seen before the next request.
    current: Option<String>,
    /// Cookies polkitd cancelled before their `Begin` arrived.
    cancelled: VecDeque<String>,
}

impl Sessions {
    fn request(&mut self, request: AgentRequest) -> Vec<PolkitEvent> {
        let mut out = Vec::new();
        match request {
            AgentRequest::Begin {
                prompt,
                responses,
                start,
                ..
            } => {
                if let Some(index) = self.cancelled.iter().position(|c| *c == prompt.cookie) {
                    // Dropping both channels ends the agent call as cancelled.
                    self.cancelled.remove(index);
                    return out;
                }
                self.pending.insert(prompt.cookie.clone(), responses);
                self.queue.push_back((prompt, start));
                self.advance(&mut out);
            }
            AgentRequest::Question { cookie, text, echo } => {
                if self.is_shown(&cookie) {
                    out.push(PolkitEvent::Question { cookie, text, echo });
                }
            }
            AgentRequest::Message {
                cookie,
                text,
                error,
            } => {
                if self.is_shown(&cookie) {
                    out.push(PolkitEvent::Message {
                        cookie,
                        text,
                        error,
                    });
                }
            }
            AgentRequest::End {
                cookie,
                success,
                message,
            } => {
                if self.pending.remove(&cookie).is_none() {
                    return out;
                }
                self.queue.retain(|(prompt, _)| prompt.cookie != cookie);
                if self.current.as_deref() != Some(cookie.as_str()) {
                    return out;
                }
                if success {
                    self.current = None;
                    out.push(PolkitEvent::Finished { cookie });
                    self.advance(&mut out);
                } else {
                    out.push(PolkitEvent::Failed {
                        cookie,
                        message: message.unwrap_or_else(|| "Authentication failed".to_string()),
                    });
                }
            }
            AgentRequest::Cancel { cookie } => {
                if !self.remove(&cookie, &mut out) {
                    if self.cancelled.len() == EARLY_CANCELS {
                        self.cancelled.pop_front();
                    }
                    self.cancelled.push_back(cookie);
                }
            }
        }
        out
    }

    fn command(&mut self, command: PolkitCommand) -> Vec<PolkitEvent> {
        let mut out = Vec::new();
        match command {
            PolkitCommand::Respond { cookie, password } => {
                if self.current.as_deref() != Some(cookie.as_str()) {
                    return out;
                }
                let Some(responses) = self.pending.get(&cookie) else {
                    return out;
                };
                // Never wait here: a helper that does not read would stall
                // every other request and command.
                match responses.try_send(password) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        tracing::warn!(
                            "dropping a polkit answer while the previous one is pending"
                        );
                    }
                    // The session is ending. Its `End` closes or fails the
                    // card, so the entry stays until then.
                    Err(TrySendError::Closed(_)) => {}
                }
            }
            PolkitCommand::Cancel { cookie } => {
                if !self.remove(&cookie, &mut out) && self.current.as_deref() == Some(&cookie) {
                    // The user closed a failed card.
                    self.current = None;
                    self.advance(&mut out);
                }
            }
        }
        out
    }

    fn is_shown(&self, cookie: &str) -> bool {
        self.current.as_deref() == Some(cookie) && self.pending.contains_key(cookie)
    }

    /// Ends a live session. Only a session that was still live reports
    /// `Cancelled`, and only a shown one moves the queue on.
    fn remove(&mut self, cookie: &str, out: &mut Vec<PolkitEvent>) -> bool {
        if self.pending.remove(cookie).is_none() {
            return false;
        }
        self.queue.retain(|(prompt, _)| prompt.cookie != cookie);
        if self.current.as_deref() == Some(cookie) {
            self.current = None;
            out.push(PolkitEvent::Cancelled {
                cookie: cookie.to_string(),
            });
            self.advance(out);
        }
        true
    }

    /// Shows the oldest queued request when the card is free.
    fn advance(&mut self, out: &mut Vec<PolkitEvent>) {
        while self.current.is_none() {
            let Some((prompt, start)) = self.queue.pop_front() else {
                return;
            };
            if start.send(()).is_err() {
                // The agent call is gone.
                self.pending.remove(&prompt.cookie);
                continue;
            }
            self.current = Some(prompt.cookie.clone());
            out.push(PolkitEvent::Prompt(prompt));
        }
    }
}

fn locale() -> String {
    std::env::var("LC_MESSAGES")
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_else(|_| "C".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::BackendError;
    use crate::event::Event;
    use crate::polkit::model::{Identity, PolkitPrompt};
    use std::sync::Mutex;
    use std::time::Duration;

    struct FakeBackend {
        requests: Mutex<Option<Sender<AgentRequest>>>,
        fail_register: bool,
    }

    impl FakeBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                requests: Mutex::new(None),
                fail_register: false,
            })
        }

        fn broken() -> Arc<Self> {
            Arc::new(Self {
                requests: Mutex::new(None),
                fail_register: true,
            })
        }

        fn sender(&self) -> Sender<AgentRequest> {
            self.requests
                .lock()
                .unwrap()
                .clone()
                .expect("the service did not register")
        }
    }

    #[async_trait::async_trait]
    impl crate::polkit::backend::PolkitBackend for FakeBackend {
        fn name(&self) -> &'static str {
            "fake"
        }

        async fn register(
            &self,
            _path: &str,
            _locale: &str,
            requests: Sender<AgentRequest>,
        ) -> Result<(), BackendError> {
            if self.fail_register {
                return Err(BackendError::Unavailable("no polkit".to_string()));
            }
            *self.requests.lock().unwrap() = Some(requests);
            Ok(())
        }

        async fn unregister(&self, _path: &str) -> Result<(), BackendError> {
            Ok(())
        }
    }

    struct Request {
        passwords: Receiver<Secret>,
        started: oneshot::Receiver<()>,
    }

    fn begin(cookie: &str) -> (AgentRequest, Request) {
        let (responses, passwords) = async_channel::bounded(1);
        let (start, started) = oneshot::channel();
        let request = AgentRequest::Begin {
            prompt: PolkitPrompt {
                cookie: cookie.to_string(),
                action_id: "org.freedesktop.systemd1.manage-units".to_string(),
                message: "Authentication is required".to_string(),
                icon_name: "dialog-password".to_string(),
                details: Vec::new(),
                username: "user".to_string(),
            },
            identities: vec![Identity::unix_user(1000)],
            responses,
            start,
        };
        (request, Request { passwords, started })
    }

    fn end(cookie: &str, success: bool) -> AgentRequest {
        AgentRequest::End {
            cookie: cookie.to_string(),
            success,
            message: (!success).then(|| "Authentication failed".to_string()),
        }
    }

    async fn next_polkit(rx: &mut Receiver<Event>) -> PolkitEvent {
        loop {
            if let Event::Polkit(event) = rx.recv().await.unwrap() {
                return event;
            }
        }
    }

    async fn started() -> (Arc<FakeBackend>, Receiver<Event>, Sender<PolkitCommand>) {
        let backend = FakeBackend::new();
        let (commands, command_rx) = async_channel::unbounded();
        let (event_tx, event_rx) = async_channel::unbounded();
        tokio::spawn(PolkitService::with_backend(backend.clone()).run(command_rx, event_tx));

        // Registration happens before the service accepts requests.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while backend.requests.lock().unwrap().is_none() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the service did not register"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        (backend, event_rx, commands)
    }

    #[tokio::test]
    async fn a_prompt_reaches_the_ui() {
        let (backend, mut events, _commands) = started().await;
        let (request, _request) = begin("cookie");
        backend.sender().send(request).await.unwrap();

        match next_polkit(&mut events).await {
            PolkitEvent::Prompt(prompt) => {
                assert_eq!(prompt.cookie, "cookie");
                assert_eq!(prompt.action_id, "org.freedesktop.systemd1.manage-units");
            }
            other => panic!("expected a prompt, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_second_prompt_waits_for_the_first() {
        let (backend, mut events, _commands) = started().await;
        let (first, mut first_request) = begin("first");
        backend.sender().send(first).await.unwrap();
        assert!(matches!(
            next_polkit(&mut events).await,
            PolkitEvent::Prompt(prompt) if prompt.cookie == "first"
        ));
        assert!(first_request.started.try_recv().is_ok());

        let (second, mut second_request) = begin("second");
        backend.sender().send(second).await.unwrap();
        // The second request neither replaces the card nor starts its helper.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(events.try_recv().is_err());
        assert!(second_request.started.try_recv().is_err());
        assert!(!first_request.passwords.is_closed());

        backend.sender().send(end("first", true)).await.unwrap();
        assert!(matches!(
            next_polkit(&mut events).await,
            PolkitEvent::Finished { cookie } if cookie == "first"
        ));
        assert!(matches!(
            next_polkit(&mut events).await,
            PolkitEvent::Prompt(prompt) if prompt.cookie == "second"
        ));
        assert!(second_request.started.await.is_ok());
    }

    #[tokio::test]
    async fn the_next_prompt_waits_until_a_failed_card_is_closed() {
        let (backend, mut events, commands) = started().await;
        let (first, _first) = begin("first");
        backend.sender().send(first).await.unwrap();
        let _ = next_polkit(&mut events).await;
        let (second, _second) = begin("second");
        backend.sender().send(second).await.unwrap();

        backend.sender().send(end("first", false)).await.unwrap();
        assert!(matches!(
            next_polkit(&mut events).await,
            PolkitEvent::Failed { cookie, .. } if cookie == "first"
        ));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(events.try_recv().is_err());

        commands
            .send(PolkitCommand::Cancel {
                cookie: "first".to_string(),
            })
            .await
            .unwrap();
        // The session was already over, so no Cancelled is reported.
        assert!(matches!(
            next_polkit(&mut events).await,
            PolkitEvent::Prompt(prompt) if prompt.cookie == "second"
        ));
    }

    #[tokio::test]
    async fn a_queued_request_cancelled_by_polkit_is_dropped_quietly() {
        let (backend, mut events, _commands) = started().await;
        let (first, _first) = begin("first");
        backend.sender().send(first).await.unwrap();
        let _ = next_polkit(&mut events).await;
        let (second, second_request) = begin("second");
        backend.sender().send(second).await.unwrap();

        backend
            .sender()
            .send(AgentRequest::Cancel {
                cookie: "second".to_string(),
            })
            .await
            .unwrap();
        assert!(second_request.started.await.is_err());
        assert!(second_request.passwords.recv().await.is_err());
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_cancel_before_begin_is_remembered() {
        let (backend, events, _commands) = started().await;
        backend
            .sender()
            .send(AgentRequest::Cancel {
                cookie: "early".to_string(),
            })
            .await
            .unwrap();
        let (request, early) = begin("early");
        backend.sender().send(request).await.unwrap();

        assert!(early.started.await.is_err());
        assert!(early.passwords.recv().await.is_err());
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_cancel_for_an_unknown_cookie_reports_nothing() {
        let (_backend, events, commands) = started().await;
        commands
            .send(PolkitCommand::Cancel {
                cookie: "nobody".to_string(),
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn questions_and_messages_reach_the_ui_for_the_shown_request() {
        let (backend, mut events, _commands) = started().await;
        let (first, _first) = begin("first");
        backend.sender().send(first).await.unwrap();
        let _ = next_polkit(&mut events).await;

        backend
            .sender()
            .send(AgentRequest::Message {
                cookie: "first".to_string(),
                text: "Place your finger".to_string(),
                error: false,
            })
            .await
            .unwrap();
        backend
            .sender()
            .send(AgentRequest::Question {
                cookie: "first".to_string(),
                text: "Verification code: ".to_string(),
                echo: true,
            })
            .await
            .unwrap();
        // A message for another cookie is not shown.
        backend
            .sender()
            .send(AgentRequest::Message {
                cookie: "other".to_string(),
                text: "ignored".to_string(),
                error: true,
            })
            .await
            .unwrap();

        assert_eq!(
            next_polkit(&mut events).await,
            PolkitEvent::Message {
                cookie: "first".to_string(),
                text: "Place your finger".to_string(),
                error: false,
            }
        );
        assert_eq!(
            next_polkit(&mut events).await,
            PolkitEvent::Question {
                cookie: "first".to_string(),
                text: "Verification code: ".to_string(),
                echo: true,
            }
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_second_answer_does_not_block_the_service() {
        let (backend, mut events, commands) = started().await;
        let (request, pending) = begin("cookie");
        backend.sender().send(request).await.unwrap();
        let _ = next_polkit(&mut events).await;

        // Nobody reads the passwords, so the second answer finds the channel full.
        for password in ["one", "two"] {
            commands
                .send(PolkitCommand::Respond {
                    cookie: "cookie".to_string(),
                    password: Secret::new(password),
                })
                .await
                .unwrap();
        }
        // The service still handles commands. A cancel on the same channel
        // is handled after both answers.
        commands
            .send(PolkitCommand::Cancel {
                cookie: "cookie".to_string(),
            })
            .await
            .unwrap();
        assert!(matches!(
            next_polkit(&mut events).await,
            PolkitEvent::Cancelled { .. }
        ));
        assert_eq!(pending.passwords.recv().await.unwrap().as_bytes(), b"one");
        assert!(pending.passwords.recv().await.is_err());
    }

    #[tokio::test]
    async fn a_password_reaches_the_helper_session() {
        let (backend, mut events, commands) = started().await;
        let (
            request,
            Request {
                passwords,
                started: _started,
            },
        ) = begin("cookie");
        backend.sender().send(request).await.unwrap();
        let _ = next_polkit(&mut events).await;

        commands
            .send(PolkitCommand::Respond {
                cookie: "cookie".to_string(),
                password: Secret::new("correct"),
            })
            .await
            .unwrap();

        let password = passwords.recv().await.unwrap();
        assert_eq!(password.as_bytes(), b"correct");
    }

    #[tokio::test]
    async fn a_successful_session_closes_the_prompt() {
        let (backend, mut events, _commands) = started().await;
        let (request, _request) = begin("cookie");
        backend.sender().send(request).await.unwrap();
        let _ = next_polkit(&mut events).await;

        backend
            .sender()
            .send(AgentRequest::End {
                cookie: "cookie".to_string(),
                success: true,
                message: None,
            })
            .await
            .unwrap();

        assert!(matches!(
            next_polkit(&mut events).await,
            PolkitEvent::Finished { .. }
        ));
    }

    #[tokio::test]
    async fn a_failed_session_reports_the_error() {
        let (backend, mut events, _commands) = started().await;
        let (request, _request) = begin("cookie");
        backend.sender().send(request).await.unwrap();
        let _ = next_polkit(&mut events).await;

        backend
            .sender()
            .send(AgentRequest::End {
                cookie: "cookie".to_string(),
                success: false,
                message: Some("Authentication failed".to_string()),
            })
            .await
            .unwrap();

        match next_polkit(&mut events).await {
            PolkitEvent::Failed { cookie, message } => {
                assert_eq!(cookie, "cookie");
                assert_eq!(message, "Authentication failed");
            }
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_cancel_closes_the_helper_session() {
        let (backend, mut events, commands) = started().await;
        let (
            request,
            Request {
                passwords,
                started: _started,
            },
        ) = begin("cookie");
        backend.sender().send(request).await.unwrap();
        let _ = next_polkit(&mut events).await;

        commands
            .send(PolkitCommand::Cancel {
                cookie: "cookie".to_string(),
            })
            .await
            .unwrap();

        assert!(matches!(
            next_polkit(&mut events).await,
            PolkitEvent::Cancelled { .. }
        ));
        assert!(passwords.recv().await.is_err());
    }

    #[tokio::test]
    async fn polkit_can_cancel_a_prompt() {
        let (backend, mut events, _commands) = started().await;
        let (
            request,
            Request {
                passwords,
                started: _started,
            },
        ) = begin("cookie");
        backend.sender().send(request).await.unwrap();
        let _ = next_polkit(&mut events).await;

        backend
            .sender()
            .send(AgentRequest::Cancel {
                cookie: "cookie".to_string(),
            })
            .await
            .unwrap();

        assert!(matches!(
            next_polkit(&mut events).await,
            PolkitEvent::Cancelled { .. }
        ));
        assert!(passwords.recv().await.is_err());
    }

    #[tokio::test]
    async fn a_missing_polkit_reports_unavailable() {
        let (_commands, command_rx) = async_channel::unbounded();
        let (event_tx, mut event_rx) = async_channel::unbounded();
        tokio::spawn(PolkitService::with_backend(FakeBackend::broken()).run(command_rx, event_tx));

        assert!(matches!(
            next_polkit(&mut event_rx).await,
            PolkitEvent::Unavailable
        ));
    }
}
