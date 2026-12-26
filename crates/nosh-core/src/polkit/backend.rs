use std::sync::Arc;

use async_channel::Sender;
use async_trait::async_trait;

use crate::error::BackendError;
use crate::polkit::model::AgentRequest;

#[async_trait]
pub trait PolkitBackend: Send + Sync {
    fn name(&self) -> &'static str;

    async fn register(
        &self,
        path: &str,
        locale: &str,
        requests: Sender<AgentRequest>,
    ) -> Result<(), BackendError>;

    async fn unregister(&self, path: &str) -> Result<(), BackendError>;
}

pub type PolkitBackendRef = Arc<dyn PolkitBackend>;
