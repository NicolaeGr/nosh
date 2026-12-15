//! The polkit agent over D-Bus.
//!
//! The shell registers as an authentication agent on the system bus and exports
//! `org.freedesktop.PolicyKit1.AuthenticationAgent`. Each `BeginAuthentication`
//! call drives one helper session and stays open until the helper reports a
//! result, because polkitd reads the outcome when the method returns.

use std::collections::HashMap;

use async_channel::{Receiver, Sender};
use async_trait::async_trait;
use tokio::sync::{oneshot, OnceCell};
use zbus::fdo::DBusProxy;
use zbus::message::Header;
use zbus::names::{UniqueName, WellKnownName};
use zbus::{interface, OwnedVariant, Proxy, Variant};

use crate::auth::model::Secret;
use crate::error::BackendError;
use crate::polkit::backend::PolkitBackend;
use crate::polkit::helper::{current_uid, username_for, HelperMessage, HelperSession};
use crate::polkit::model::{AgentRequest, Identity, PolkitPrompt};

pub const POLKIT_SERVICE: &str = "org.freedesktop.PolicyKit1";
pub const POLKIT_AUTHORITY_PATH: &str = "/org/freedesktop/PolicyKit1/Authority";
pub const POLKIT_AUTHORITY_INTERFACE: &str = "org.freedesktop.PolicyKit1.Authority";
pub const POLKIT_AGENT_INTERFACE: &str = "org.freedesktop.PolicyKit1.AuthenticationAgent";
pub const POLKIT_AGENT_PATH: &str = "/org/nosh/PolicyKit1/AuthenticationAgent";

pub struct PolkitAgentBackend {
    connection: OnceCell<zbus::Connection>,
}

impl PolkitAgentBackend {
    pub fn new() -> Self {
        Self {
            connection: OnceCell::new(),
        }
    }

    async fn connection(&self) -> Result<&zbus::Connection, BackendError> {
        self.connection
            .get_or_try_init(|| async {
                zbus::Connection::system()
                    .await
                    .map_err(|error| BackendError::Unavailable(error.to_string()))
            })
            .await
    }

    async fn authority(&self) -> Result<Proxy<'_>, BackendError> {
        let connection = self.connection().await?;
        Proxy::new(
            connection,
            POLKIT_SERVICE,
            POLKIT_AUTHORITY_PATH,
            POLKIT_AUTHORITY_INTERFACE,
        )
        .await
        .map_err(dbus_error)
    }
}

impl Default for PolkitAgentBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl PolkitBackend for PolkitAgentBackend {
    fn name(&self) -> &'static str {
        "polkit"
    }

    async fn register(
        &self,
        path: &str,
        locale: &str,
        requests: Sender<AgentRequest>,
    ) -> Result<(), BackendError> {
        let connection = self.connection().await?;
        let exported = connection
            .object_server()
            .at(
                path,
                AuthenticationAgentInterface {
                    connection: connection.clone(),
                    requests,
                },
            )
            .await
            .map_err(dbus_error)?;
        if exported.is_some() {
            return Err(BackendError::Unavailable(
                "the polkit agent object is already exported".to_string(),
            ));
        }

        let authority = self.authority().await?;
        let subject = subject(connection).await;
        if let Err(error) = authority
            .call::<_, _, ()>("RegisterAuthenticationAgent", &(subject, locale, path))
            .await
        {
            let _ = connection
                .object_server()
                .remove::<AuthenticationAgentInterface, _>(path)
                .await;
            return Err(dbus_error(error));
        }

        Ok(())
    }

    async fn unregister(&self, path: &str) -> Result<(), BackendError> {
        let connection = self.connection().await?;
        let authority = self.authority().await?;
        let subject = subject(connection).await;
        let result = authority
            .call::<_, _, ()>("UnregisterAuthenticationAgent", &(subject, path))
            .await;
        let _ = connection
            .object_server()
            .remove::<AuthenticationAgentInterface, _>(path)
            .await;
        result.map_err(dbus_error)
    }
}

/// The subject the agent registers for.
///
/// A session subject covers every process in the user's session, which is where
/// `systemctl`, `pkexec`, and graphical applications live. When the session id
/// is missing, the user's display session is asked from logind, because a shell
/// started by the systemd user manager sits outside the session cgroup. The
/// process subject is the last fallback, and polkit rejects it without the
/// start time.
async fn subject(connection: &zbus::Connection) -> (String, HashMap<String, OwnedVariant>) {
    let mut details = HashMap::new();

    let session = match std::env::var("XDG_SESSION_ID") {
        Ok(session) if !session.is_empty() => Some(session),
        _ => crate::power::logind::display_session(connection)
            .await
            .map_err(|error| {
                tracing::warn!(
                    %error,
                    "the display session is unknown, falling back to the process subject"
                );
            })
            .ok(),
    };
    if let Some(session) = session {
        details.insert("session-id".to_string(), string_value(session));
        return ("unix-session".to_string(), details);
    }

    details.insert("pid".to_string(), OwnedVariant::from(std::process::id()));
    if let Some(start_time) = process_start_time() {
        details.insert("start-time".to_string(), OwnedVariant::from(start_time));
    }
    ("unix-process".to_string(), details)
}

/// The start time of this process, read from `/proc/self/stat` field 22.
///
/// polkit stores the raw clock ticks and rejects a process subject without it.
fn process_start_time() -> Option<u64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // Only the command name can hold a `)`, so the fields after it split cleanly.
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    // The first value after the command name is field 3, so field 22 is index 19.
    fields.get(19)?.parse().ok()
}

fn string_value(value: String) -> OwnedVariant {
    OwnedVariant::try_from(Variant::from(value)).expect("a string is a valid variant")
}

struct AuthenticationAgentInterface {
    connection: zbus::Connection,
    requests: Sender<AgentRequest>,
}

/// The errors the agent returns to polkitd.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.PolicyKit1.Error")]
enum AgentError {
    #[zbus(error)]
    ZBus(zbus::Error),
    /// The request was refused before a prompt was shown.
    Failed(String),
    /// The user dismissed the prompt. polkitd records the request as
    /// dismissed rather than as a failed attempt.
    Cancelled(String),
}

#[interface(name = "org.freedesktop.PolicyKit1.AuthenticationAgent")]
impl AuthenticationAgentInterface {
    // The arguments are the D-Bus method signature and cannot be grouped.
    #[allow(clippy::too_many_arguments)]
    async fn begin_authentication(
        &self,
        action_id: String,
        message: String,
        icon_name: String,
        details: HashMap<String, String>,
        cookie: String,
        identities: Vec<(String, HashMap<String, OwnedVariant>)>,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<(), AgentError> {
        // Only polkitd may ask for a password. Without this check any process
        // on the system bus could pop the card and feed a cookie of its choice
        // to the privileged helper. polkitd does not run as root, so the
        // caller is compared with the owner of the polkit bus name.
        if !sender_is_polkit(&self.connection, &header).await {
            tracing::warn!(
                "ignoring a polkit authentication request from a sender other than polkitd"
            );
            return Err(AgentError::Failed(
                "Only polkitd may begin an authentication".to_string(),
            ));
        }

        let identities: Vec<Identity> = identities
            .into_iter()
            .map(|(kind, details)| Identity {
                uid: details
                    .get("uid")
                    .and_then(|value| u32::try_from(value).ok()),
                kind,
            })
            .collect();
        let username = identity_username(&identities);

        let mut details: Vec<(String, String)> = details.into_iter().collect();
        details.sort();

        let prompt = PolkitPrompt {
            cookie: cookie.clone(),
            action_id,
            message,
            icon_name,
            details,
            username: username.clone().unwrap_or_default(),
        };

        // Register the request before anything else, so a cancel that arrives
        // while the helper starts finds it.
        let (responses, passwords) = async_channel::bounded(1);
        let (start, started) = oneshot::channel();
        if self
            .requests
            .send(AgentRequest::Begin {
                prompt,
                identities,
                responses,
                start,
            })
            .await
            .is_err()
        {
            return Err(AgentError::Cancelled(
                "The authentication agent is stopping".to_string(),
            ));
        }

        let outcome = authenticate(&self.requests, &cookie, username, &passwords, started).await;
        let (success, message) = match outcome {
            Outcome::Cancelled => {
                return Err(AgentError::Cancelled(
                    "The authentication was dismissed".to_string(),
                ));
            }
            Outcome::Success => (true, None),
            Outcome::Failed(message) => (false, Some(message)),
        };
        let _ = self
            .requests
            .send(AgentRequest::End {
                cookie,
                success,
                message,
            })
            .await;
        // polkitd reads the result from the helper, so a failed attempt is
        // not an error of the call.
        Ok(())
    }

    async fn cancel_authentication(
        &self,
        cookie: String,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<(), AgentError> {
        if !sender_is_polkit(&self.connection, &header).await {
            tracing::warn!("ignoring a polkit cancel from a sender other than polkitd");
            return Err(AgentError::Failed(
                "Only polkitd may cancel an authentication".to_string(),
            ));
        }
        let _ = self.requests.send(AgentRequest::Cancel { cookie }).await;
        Ok(())
    }
}

/// How one helper session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    Success,
    Failed(String),
    /// polkitd or the user cancelled. The helper is dropped and killed.
    Cancelled,
}

const HELPER_STOPPED: &str = "The authentication helper stopped";

/// Waits until the card shows the request, then runs one helper session.
async fn authenticate(
    requests: &Sender<AgentRequest>,
    cookie: &str,
    username: Option<String>,
    passwords: &Receiver<Secret>,
    started: oneshot::Receiver<()>,
) -> Outcome {
    // The service drops the start sender when the request is cancelled while
    // it waits in the queue.
    if started.await.is_err() {
        return Outcome::Cancelled;
    }
    let Some(username) = username else {
        tracing::warn!("the polkit request named no resolvable user");
        return Outcome::Failed("The requested user is not known".to_string());
    };
    let mut helper = match HelperSession::start(&username, cookie).await {
        Ok(helper) => helper,
        Err(error) => {
            tracing::warn!(%error, "the polkit helper could not be started");
            return Outcome::Failed("The authentication helper is not available".to_string());
        }
    };
    // The helper is dropped on return, which kills a spawned helper and closes
    // the socket of a socket-activated one.
    drive(&mut helper, cookie, requests, passwords).await
}

/// Feeds the helper until it reports a result or the request is cancelled.
///
/// Every read from the helper races the password channel, whose closing means
/// the request was cancelled. A PAM module such as pam_fprintd can succeed
/// without any answer from the agent, so a cancel must end the session at any
/// point, not only while a password is awaited.
async fn drive(
    helper: &mut HelperSession,
    cookie: &str,
    requests: &Sender<AgentRequest>,
    passwords: &Receiver<Secret>,
) -> Outcome {
    // The card takes input as soon as it opens, which can be before PAM asks.
    // Such a password waits for the first secret prompt.
    let mut early: Option<Secret> = None;
    loop {
        let message = tokio::select! {
            biased;
            answer = passwords.recv() => {
                match answer {
                    Ok(password) => {
                        early = Some(password);
                        continue;
                    }
                    Err(_) => return Outcome::Cancelled,
                }
            }
            message = helper.next() => message,
        };
        let Some(message) = message else {
            return Outcome::Failed(HELPER_STOPPED.to_string());
        };
        let error = matches!(message, HelperMessage::Error(_));
        match message {
            HelperMessage::Prompt { text, echo } => {
                // A visible prompt asks for something other than a password.
                let waiting = if echo { None } else { early.take() };
                early = None;
                let password = match waiting {
                    Some(password) => password,
                    None => {
                        let question = AgentRequest::Question {
                            cookie: cookie.to_string(),
                            text,
                            echo,
                        };
                        if requests.send(question).await.is_err() {
                            return Outcome::Cancelled;
                        }
                        // PAM blocks for the answer, so a message from the
                        // helper here means the session is already over.
                        tokio::select! {
                            biased;
                            answer = passwords.recv() => match answer {
                                Ok(password) => password,
                                Err(_) => return Outcome::Cancelled,
                            },
                            message = helper.next() => return finished(message),
                        }
                    }
                };
                if helper.respond(password.as_bytes()).await.is_err() {
                    return Outcome::Failed(HELPER_STOPPED.to_string());
                }
            }
            HelperMessage::Info(text) | HelperMessage::Error(text) => {
                let request = AgentRequest::Message {
                    cookie: cookie.to_string(),
                    text,
                    error,
                };
                if requests.send(request).await.is_err() {
                    return Outcome::Cancelled;
                }
            }
            HelperMessage::Success => return Outcome::Success,
            HelperMessage::Failure => return Outcome::Failed("Authentication failed".to_string()),
        }
    }
}

/// The outcome of a helper that spoke while it should have been waiting.
fn finished(message: Option<HelperMessage>) -> Outcome {
    match message {
        Some(HelperMessage::Success) => Outcome::Success,
        Some(HelperMessage::Failure) => Outcome::Failed("Authentication failed".to_string()),
        _ => Outcome::Failed(HELPER_STOPPED.to_string()),
    }
}

/// Whether the caller of a D-Bus method is polkitd, the current owner of the
/// `org.freedesktop.PolicyKit1` bus name.
async fn sender_is_polkit(connection: &zbus::Connection, header: &Header<'_>) -> bool {
    let Some(sender) = header.sender() else {
        return false;
    };
    let bus = match DBusProxy::new(connection).await {
        Ok(bus) => bus,
        Err(error) => {
            tracing::warn!(%error, "the polkit caller could not be looked up");
            return false;
        }
    };
    let name = WellKnownName::from_static_str_unchecked(POLKIT_SERVICE);
    match bus.get_name_owner(name.into()).await {
        Ok(owner) => is_owner(sender, &owner),
        Err(error) => {
            tracing::warn!(%error, "the owner of the polkit bus name could not be read");
            false
        }
    }
}

/// Unique names are never reused on a bus, so a match means the caller is the
/// process that owns the name right now.
fn is_owner(sender: &UniqueName<'_>, owner: &UniqueName<'_>) -> bool {
    sender == owner
}

/// The name PAM authenticates for an identity list.
///
/// The `$USER` environment variable is never used, because a process can
/// change it. The uid from the request, or the agent's own uid, is resolved
/// through NSS the same way polkit resolves it.
fn identity_username(identities: &[Identity]) -> Option<String> {
    username_for(select_uid(identities, current_uid()))
}

/// The uid to authenticate as. polkitd lists every admin when an action needs
/// admin rights, in no particular order, so the session user wins whenever it
/// is listed; otherwise the prompt would ask for another admin's password.
fn select_uid(identities: &[Identity], current: u32) -> u32 {
    let users: Vec<u32> = identities
        .iter()
        .filter(|identity| identity.kind == "unix-user")
        .filter_map(|identity| identity.uid)
        .collect();
    if users.contains(&current) {
        current
    } else {
        users.first().copied().unwrap_or(current)
    }
}

fn dbus_error(error: zbus::Error) -> BackendError {
    if let zbus::Error::MethodError(name, _, _) = &error {
        if name.as_str() == "org.freedesktop.DBus.Error.AccessDenied" {
            return BackendError::Message(
                "Another authentication agent already handles this session".to_string(),
            );
        }
    }
    BackendError::Unavailable(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};

    /// The helper's end of a fake helper session.
    struct FakeHelper {
        lines: BufReader<ReadHalf<DuplexStream>>,
        writer: WriteHalf<DuplexStream>,
    }

    impl FakeHelper {
        async fn say(&mut self, line: &str) {
            self.writer.write_all(line.as_bytes()).await.unwrap();
            self.writer.write_all(b"\n").await.unwrap();
            self.writer.flush().await.unwrap();
        }

        async fn hear(&mut self) -> String {
            let mut line = String::new();
            self.lines.read_line(&mut line).await.unwrap();
            line.trim_end_matches('\n').to_string()
        }
    }

    struct Harness {
        helper: FakeHelper,
        answers: Sender<Secret>,
        requests: Receiver<AgentRequest>,
        outcome: tokio::task::JoinHandle<Outcome>,
    }

    fn harness() -> Harness {
        let (agent_side, helper_side) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(agent_side);
        let mut session = HelperSession::from_streams(reader, writer);
        let (helper_reader, helper_writer) = tokio::io::split(helper_side);
        let (answers, passwords) = async_channel::bounded(1);
        let (requests_tx, requests) = async_channel::unbounded();
        let outcome =
            tokio::spawn(
                async move { drive(&mut session, "cookie", &requests_tx, &passwords).await },
            );
        Harness {
            helper: FakeHelper {
                lines: BufReader::new(helper_reader),
                writer: helper_writer,
            },
            answers,
            requests,
            outcome,
        }
    }

    async fn expect_question(requests: &Receiver<AgentRequest>) -> (String, bool) {
        match requests.recv().await.unwrap() {
            AgentRequest::Question { cookie, text, echo } => {
                assert_eq!(cookie, "cookie");
                (text, echo)
            }
            other => panic!("expected a question, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_password_prompt_is_answered_and_succeeds() {
        let mut h = harness();
        h.helper.say("PAM_PROMPT_ECHO_OFF Password: ").await;
        assert_eq!(
            expect_question(&h.requests).await,
            ("Password: ".to_string(), false)
        );
        h.answers.send(Secret::new("hunter2")).await.unwrap();
        assert_eq!(h.helper.hear().await, "hunter2");
        h.helper.say("SUCCESS").await;
        assert_eq!(h.outcome.await.unwrap(), Outcome::Success);
    }

    #[tokio::test]
    async fn a_second_prompt_is_forwarded_with_its_text_and_echo() {
        let mut h = harness();
        h.helper.say("PAM_PROMPT_ECHO_OFF Password: ").await;
        let _ = expect_question(&h.requests).await;
        h.answers.send(Secret::new("hunter2")).await.unwrap();
        assert_eq!(h.helper.hear().await, "hunter2");

        h.helper.say("PAM_ERROR_MSG Code required").await;
        h.helper.say("PAM_PROMPT_ECHO_ON Verification code: ").await;
        match h.requests.recv().await.unwrap() {
            AgentRequest::Message { text, error, .. } => {
                assert_eq!(text, "Code required");
                assert!(error);
            }
            other => panic!("expected a message, got {other:?}"),
        }
        assert_eq!(
            expect_question(&h.requests).await,
            ("Verification code: ".to_string(), true)
        );
        h.answers.send(Secret::new("123456")).await.unwrap();
        assert_eq!(h.helper.hear().await, "123456");
        h.helper.say("SUCCESS").await;
        assert_eq!(h.outcome.await.unwrap(), Outcome::Success);
    }

    #[tokio::test]
    async fn a_password_typed_before_the_prompt_answers_it() {
        let mut h = harness();
        h.answers.send(Secret::new("early")).await.unwrap();
        // Let drive take the early answer before PAM asks.
        while !h.answers.is_empty() {
            tokio::task::yield_now().await;
        }
        h.helper.say("PAM_PROMPT_ECHO_OFF Password: ").await;
        assert_eq!(h.helper.hear().await, "early");
        h.helper.say("SUCCESS").await;
        assert_eq!(h.outcome.await.unwrap(), Outcome::Success);
        // No question was needed.
        assert!(h.requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_cancel_while_a_fingerprint_is_awaited_ends_the_session() {
        let mut h = harness();
        h.helper
            .say("PAM_TEXT_INFO Place your finger on the reader")
            .await;
        match h.requests.recv().await.unwrap() {
            AgentRequest::Message { text, error, .. } => {
                assert_eq!(text, "Place your finger on the reader");
                assert!(!error);
            }
            other => panic!("expected a message, got {other:?}"),
        }
        // The user cancels, and the finger lands at the same moment.
        h.answers.close();
        h.helper.say("SUCCESS").await;
        assert_eq!(h.outcome.await.unwrap(), Outcome::Cancelled);
    }

    #[tokio::test]
    async fn a_cancel_after_the_password_was_sent_ends_the_session() {
        let mut h = harness();
        h.helper.say("PAM_PROMPT_ECHO_OFF Password: ").await;
        let _ = expect_question(&h.requests).await;
        h.answers.send(Secret::new("hunter2")).await.unwrap();
        assert_eq!(h.helper.hear().await, "hunter2");
        h.answers.close();
        assert_eq!(h.outcome.await.unwrap(), Outcome::Cancelled);
    }

    #[tokio::test]
    async fn a_cancel_while_a_password_is_awaited_ends_the_session() {
        let mut h = harness();
        h.helper.say("PAM_PROMPT_ECHO_OFF Password: ").await;
        let _ = expect_question(&h.requests).await;
        h.answers.close();
        assert_eq!(h.outcome.await.unwrap(), Outcome::Cancelled);
    }

    #[tokio::test]
    async fn a_rejected_password_fails() {
        let mut h = harness();
        h.helper.say("PAM_PROMPT_ECHO_OFF Password: ").await;
        let _ = expect_question(&h.requests).await;
        h.answers.send(Secret::new("wrong")).await.unwrap();
        assert_eq!(h.helper.hear().await, "wrong");
        h.helper.say("FAILURE").await;
        assert_eq!(
            h.outcome.await.unwrap(),
            Outcome::Failed("Authentication failed".to_string())
        );
    }

    #[tokio::test]
    async fn a_helper_that_closes_the_stream_fails() {
        let h = harness();
        drop(h.helper);
        assert_eq!(
            h.outcome.await.unwrap(),
            Outcome::Failed(HELPER_STOPPED.to_string())
        );
    }

    #[test]
    fn only_the_owner_of_the_polkit_name_is_polkitd() {
        let polkitd = UniqueName::try_from(":1.7").unwrap();
        let other = UniqueName::try_from(":1.42").unwrap();
        assert!(is_owner(&polkitd, &polkitd));
        assert!(!is_owner(&other, &polkitd));
    }

    #[test]
    fn the_process_start_time_is_read_for_the_subject_fallback() {
        let start = process_start_time().expect("/proc/self/stat is readable");
        assert!(start > 0);
    }

    #[test]
    fn a_string_value_carries_a_string_variant() {
        let value = string_value("3".to_string());
        assert_eq!(<&str>::try_from(&value).unwrap(), "3");
    }

    #[test]
    fn a_request_without_a_user_identity_names_the_process_user() {
        let identities = [Identity {
            kind: "unix-session".to_string(),
            uid: None,
        }];
        assert_eq!(identity_username(&identities), username_for(current_uid()));
    }

    #[test]
    fn the_first_unix_user_identity_names_the_user() {
        let identities = [
            Identity {
                kind: "unix-session".to_string(),
                uid: None,
            },
            Identity::unix_user(current_uid()),
        ];
        assert_eq!(identity_username(&identities), username_for(current_uid()));
    }

    #[test]
    fn the_session_user_wins_over_an_earlier_admin() {
        let identities = [
            Identity::unix_user(0),
            Identity::unix_user(1001),
            Identity::unix_user(1000),
        ];
        assert_eq!(select_uid(&identities, 1000), 1000);
    }

    #[test]
    fn another_admin_is_used_when_the_session_user_is_not_listed() {
        let identities = [Identity::unix_user(1001), Identity::unix_user(0)];
        assert_eq!(select_uid(&identities, 1000), 1001);
    }

    #[test]
    fn no_user_identity_falls_back_to_the_session_user() {
        let identities = [Identity {
            kind: "unix-group".to_string(),
            uid: None,
        }];
        assert_eq!(select_uid(&identities, 1000), 1000);
    }
}
