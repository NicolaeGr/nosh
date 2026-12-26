use std::fmt;

use zeroize::Zeroize;

/// A password buffer that is zeroed on drop.
///
/// The wipe uses volatile writes, so the compiler cannot remove it as a dead
/// store, and it covers the spare capacity of the buffer too. `Clone` stays
/// because the command enums that carry a secret are cloneable; every clone
/// wipes its own buffer.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(Vec<u8>);

impl Secret {
    pub fn new(value: impl Into<Vec<u8>>) -> Self {
        Self(value.into())
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Secret(<redacted>)")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthRequest {
    pub username: String,
    pub password: Secret,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthFailure {
    /// The credentials were wrong. Only these count toward the lockout.
    Rejected(String),
    Error(String),
}

impl AuthFailure {
    pub fn message(&self) -> &str {
        match self {
            Self::Rejected(message) | Self::Error(message) => message,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthResult {
    pub request_id: u64,
    pub error: Option<String>,
    pub messages: Vec<String>,
}

impl AuthResult {
    pub fn success(request_id: u64) -> Self {
        Self {
            request_id,
            error: None,
            messages: Vec::new(),
        }
    }

    pub fn failed(request_id: u64, message: impl Into<String>) -> Self {
        Self {
            request_id,
            error: Some(message.into()),
            messages: Vec::new(),
        }
    }

    pub fn with_messages(mut self, messages: Vec<String>) -> Self {
        self.messages = messages;
        self
    }

    pub fn is_success(&self) -> bool {
        self.error.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthCommand {
    Authenticate {
        request_id: u64,
        username: String,
        password: Secret,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthEvent {
    Finished(AuthResult),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_never_appears_in_debug_output() {
        let secret = Secret::new("hunter2");
        assert_eq!(format!("{secret:?}"), "Secret(<redacted>)");
    }

    #[test]
    fn secrets_compare_by_content() {
        assert_eq!(Secret::new("a"), Secret::new("a"));
        assert_ne!(Secret::new("a"), Secret::new("b"));
    }

    #[test]
    fn an_empty_secret_is_reported() {
        assert!(Secret::new("").is_empty());
        assert!(!Secret::new("x").is_empty());
    }
}
