use async_channel::Sender;
use tokio::sync::oneshot;

use crate::auth::model::Secret;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub kind: String,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolkitPrompt {
    pub cookie: String,
    pub action_id: String,
    pub message: String,
    pub icon_name: String,
    pub details: Vec<(String, String)>,
    pub username: String,
}

#[derive(Debug)]
pub enum AgentRequest {
    Begin {
        prompt: PolkitPrompt,
        identities: Vec<Identity>,
        responses: Sender<Secret>,
        /// Fired when the card shows this request. The agent starts the helper
        /// only then, so a queued request does not hold the fingerprint reader
        /// or another PAM device. Dropping it cancels the session.
        start: oneshot::Sender<()>,
    },
    Question {
        cookie: String,
        text: String,
        echo: bool,
    },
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolkitEvent {
    Prompt(PolkitPrompt),
    Question {
        cookie: String,
        text: String,
        echo: bool,
    },
    Message {
        cookie: String,
        text: String,
        error: bool,
    },
    Failed {
        cookie: String,
        message: String,
    },
    Finished {
        cookie: String,
    },
    Cancelled {
        cookie: String,
    },
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolkitCommand {
    Respond { cookie: String, password: Secret },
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
