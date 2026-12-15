//! Polkit authentication prompts.
//!
//! polkitd asks the registered agent to collect a password. The agent drives
//! polkit's privileged helper, which runs PAM and reports success to polkitd.

use async_channel::Sender;
use tokio::sync::oneshot;

use crate::auth::model::Secret;

/// One identity polkit offered for a prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// `unix-user`, `unix-group`, or `unix-session`.
    pub kind: String,
    /// The user id when the identity is a `unix-user`.
    pub uid: Option<u32>,
}

impl Identity {
    pub fn unix_user(uid: u32) -> Self {
        Self {
            kind: "unix-user".to_string(),
            uid: Some(uid),
        }
    }
}

/// A question from polkitd.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolkitPrompt {
    /// The opaque value that ties a helper session to polkitd. Never shown.
    pub cookie: String,
    pub action_id: String,
    pub message: String,
    pub icon_name: String,
    /// Extra action fields. Display only.
    pub details: Vec<(String, String)>,
    /// The user whose password PAM asks for. Empty when polkit named a user
    /// that does not resolve, and the request fails right away.
    pub username: String,
}

/// The agent interface talks to the service through this enum.
///
/// `BeginAuthentication` stays open until `End` arrives, because polkitd reads
/// the authentication result when the method returns.
#[derive(Debug)]
pub enum AgentRequest {
    /// A new request. It is registered before the helper starts, so a cancel
    /// that follows right away is never lost.
    Begin {
        prompt: PolkitPrompt,
        identities: Vec<Identity>,
        /// Passwords from the UI. Closing the channel cancels the session.
        responses: Sender<Secret>,
        /// Fired when the card shows this request. The agent starts the helper
        /// only then, so a queued request does not hold the fingerprint reader
        /// or another PAM device. Dropping it cancels the session.
        start: oneshot::Sender<()>,
    },
    /// PAM asks for a value. The card takes input again.
    Question {
        cookie: String,
        text: String,
        echo: bool,
    },
    /// Text from PAM that needs no answer.
    Message {
        cookie: String,
        text: String,
        error: bool,
    },
    End {
        cookie: String,
        success: bool,
        message: Option<String>,
    },
    Cancel {
        cookie: String,
    },
}

/// What the UI shows and hears about a prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolkitEvent {
    /// A password is needed. The card opens for this request.
    Prompt(PolkitPrompt),
    /// PAM asks for a value, such as a password or a one-time code. `text` is
    /// PAM's own prompt and `echo` is true when the input is not secret.
    Question {
        cookie: String,
        text: String,
        echo: bool,
    },
    /// Text from PAM to show on the card, such as "Place your finger".
    Message {
        cookie: String,
        text: String,
        error: bool,
    },
    /// The password was rejected. The session is over.
    Failed { cookie: String, message: String },
    /// The password was accepted and polkitd was told.
    Finished { cookie: String },
    /// polkitd or the user cancelled the prompt.
    Cancelled { cookie: String },
    /// polkitd is missing or another authentication agent already answered.
    Unavailable,
}

/// A command for the polkit agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolkitCommand {
    /// Answer a polkit prompt with the user's password.
    Respond { cookie: String, password: Secret },
    /// Dismiss a polkit prompt without answering it.
    Cancel { cookie: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_identity_built_for_the_session_user_carries_the_uid() {
        let identity = Identity::unix_user(1000);
        assert_eq!(identity.kind, "unix-user");
        assert_eq!(identity.uid, Some(1000));
    }
}
