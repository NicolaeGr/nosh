//! The BlueZ pairing agent.
//!
//! The system bus lets only root, which BlueZ runs as, call `Agent1`. The agent
//! still answers only for the device the user chose to pair.

use async_channel::Sender;
use tokio::sync::oneshot;
use zbus::{interface, ObjectPath};

use crate::bluetooth::backend::AgentRequest;
use crate::bluetooth::model::{PairingPrompt, PairingRequest};

pub(super) const AGENT_PATH: &str = "/org/nosh/bluetooth/agent";
pub(super) const AGENT_CAPABILITY: &str = "KeyboardDisplay";

pub(super) struct PairingAgent {
    pub device: String,
    pub requests: Sender<AgentRequest>,
}

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.bluez.Error")]
pub(super) enum AgentError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Rejected(String),
}

fn rejected() -> AgentError {
    AgentError::Rejected("The pairing was refused".to_string())
}

impl PairingAgent {
    fn authorize(&self, device: &ObjectPath<'_>) -> Result<(), AgentError> {
        if device.as_str() == self.device {
            Ok(())
        } else {
            Err(rejected())
        }
    }

    async fn send(
        &self,
        device: &ObjectPath<'_>,
        request: PairingRequest,
        answer: Option<oneshot::Sender<String>>,
    ) -> Result<(), AgentError> {
        self.authorize(device)?;
        let prompt = PairingPrompt {
            device: self.device.clone(),
            request,
        };
        self.requests
            .send(AgentRequest { prompt, answer })
            .await
            .map_err(|_| rejected())
    }

    async fn ask(
        &self,
        device: &ObjectPath<'_>,
        request: PairingRequest,
    ) -> Result<String, AgentError> {
        let (answer, answered) = oneshot::channel();
        self.send(device, request, Some(answer)).await?;
        answered.await.map_err(|_| rejected())
    }
}

#[interface(name = "org.bluez.Agent1")]
impl PairingAgent {
    async fn release(&self) {}

    async fn cancel(&self) {}

    async fn request_pin_code(&self, device: ObjectPath<'_>) -> Result<String, AgentError> {
        self.ask(&device, PairingRequest::Enter).await
    }

    async fn request_passkey(&self, device: ObjectPath<'_>) -> Result<u32, AgentError> {
        let code = self.ask(&device, PairingRequest::Enter).await?;
        code.parse().map_err(|_| rejected())
    }

    async fn display_pin_code(
        &self,
        device: ObjectPath<'_>,
        code: String,
    ) -> Result<(), AgentError> {
        self.send(&device, PairingRequest::Show(code), None).await
    }

    async fn display_passkey(
        &self,
        device: ObjectPath<'_>,
        passkey: u32,
        _entered: u16,
    ) -> Result<(), AgentError> {
        self.send(&device, PairingRequest::Show(passkey_text(passkey)), None)
            .await
    }

    async fn request_confirmation(
        &self,
        device: ObjectPath<'_>,
        passkey: u32,
    ) -> Result<(), AgentError> {
        self.ask(&device, PairingRequest::Confirm(passkey_text(passkey)))
            .await
            .map(|_| ())
    }

    async fn request_authorization(&self, device: ObjectPath<'_>) -> Result<(), AgentError> {
        self.authorize(&device)
    }

    async fn authorize_service(
        &self,
        device: ObjectPath<'_>,
        _uuid: String,
    ) -> Result<(), AgentError> {
        self.authorize(&device)
    }
}

fn passkey_text(passkey: u32) -> String {
    format!("{passkey:06}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEVICE: &str = "/org/bluez/hci0/dev_1";

    fn agent() -> (PairingAgent, async_channel::Receiver<AgentRequest>) {
        let (requests, receiver) = async_channel::unbounded();
        let agent = PairingAgent {
            device: DEVICE.to_string(),
            requests,
        };
        (agent, receiver)
    }

    fn path(path: &str) -> ObjectPath<'_> {
        ObjectPath::try_from(path).unwrap()
    }

    #[tokio::test]
    async fn a_confirmation_waits_for_the_user() {
        let (agent, requests) = agent();
        let user = tokio::spawn(async move {
            let request = requests.recv().await.unwrap();
            let code = PairingRequest::Confirm("001234".to_string());
            assert_eq!(request.prompt.request, code);
            request.answer.unwrap().send(String::new()).unwrap();
            // Dropping the answer refuses the second request.
            drop(requests.recv().await.unwrap());
        });

        assert!(agent.request_confirmation(path(DEVICE), 1234).await.is_ok());
        assert!(agent
            .request_confirmation(path(DEVICE), 1234)
            .await
            .is_err());
        user.await.unwrap();
    }

    #[tokio::test]
    async fn other_devices_are_refused() {
        let (agent, requests) = agent();
        let other = "/org/bluez/hci0/dev_2";
        assert!(agent.request_authorization(path(other)).await.is_err());
        assert!(agent.request_confirmation(path(other), 1).await.is_err());
        assert!(agent.request_authorization(path(DEVICE)).await.is_ok());
        assert!(requests.is_empty());
    }
}
